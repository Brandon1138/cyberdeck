//! Log-specific validation order and diagnostics. Lease checks nested
//! versions after unknown fields are stripped. The other logs check raw JSON.
use super::{Result, StoreError, seen_ids::SeenIds, string, wire};
use crate::jsjson;
use serde_json::Value;
use std::path::Path;

pub(super) enum Log<'a> {
    Lease,
    Coordination(&'a Path),
    Notification,
}

pub(super) fn syntax(line: &str, error: &serde_json::Error) -> String {
    // Use the same scanner that the protocol uses for V8 error positions.
    match jsjson::raw::<&serde_json::value::RawValue>(line) {
        Ok(_) => jsjson::syntax_message(line, error),
        Err(raw) => jsjson::syntax_message(line, &raw),
    }
}

impl Log<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::Lease => "lease",
            Self::Coordination(_) => "worker coordination",
            Self::Notification => "notification",
        }
    }

    fn location(&self, n: Option<usize>) -> String {
        let path = match self {
            Self::Coordination(path) => format!(" in {}", path.display()),
            _ => String::new(),
        };
        match n {
            Some(line) => format!("{path} at line {line}"),
            None => path,
        }
    }

    fn version(&self, value: &Value, n: Option<usize>) -> Result<()> {
        if let Some(version) = value["schemaVersion"].as_f64().filter(|v| *v != 1.0) {
            let name = self.name();
            let at = self.location(n);
            let version = jsjson::stringify(&Value::from(version))?;
            return Err(StoreError::diagnostic(
                "SCHEMA_VERSION_UNSUPPORTED",
                format!("Unsupported {name} schema version {version}{at}"),
                n,
            ));
        }
        Ok(())
    }

    pub(super) fn versions(&self, value: &Value, n: Option<usize>) -> Result<()> {
        for node in jsjson::walk(value).filter(|n| n.is_object()) {
            self.version(node, n)?;
        }
        Ok(())
    }

    pub(super) fn record(&self, line: &str, n: usize, seen: &mut SeenIds) -> Result<Value> {
        let row = self.parse_record(line, n)?;
        self.remember(&row, n, seen)?;
        Ok(row.into_value())
    }

    // Parsing can run in parallel. Duplicate detection must stay in file
    // order, including relative to syntax and schema errors in later lines.
    pub(super) fn parse_record(&self, line: &str, n: usize) -> Result<jsjson::Document> {
        let name = self.name();
        let loc = || self.location(Some(n));
        let corrupt = |message| StoreError::diagnostic("STORE_CORRUPT", message, Some(n));
        if wire::trim(line).is_empty() {
            return Err(corrupt(format!("Blank {name} record{}", loc())));
        }
        let raw = jsjson::document(line).map_err(|error| {
            let mut message = format!("Invalid {name} JSON{}", loc());
            if !matches!(self, Self::Notification) {
                message.push_str(": ");
                message.push_str(&syntax(line, &error));
            }
            corrupt(message)
        })?;
        let schema = match self {
            Self::Lease => "lease",
            Self::Coordination(_) => "coordination",
            Self::Notification => "notification",
        };
        if matches!(self, Self::Lease) {
            self.version(&raw, Some(n))?;
        } else {
            self.versions(&raw, Some(n))?;
        }
        let row = jsjson::Document(wire::parse(schema, &raw).map_err(|_| {
            let mut message = format!("Invalid {name} record{}", loc());
            if !matches!(self, Self::Notification) {
                message.push_str(": ");
                message.push_str(&wire::diagnostics(schema, &raw, true));
            }
            corrupt(message)
        })?);
        if matches!(self, Self::Lease) {
            self.versions(&row, Some(n))?;
        }
        Ok(row)
    }

    pub(super) fn remember(&self, row: &Value, n: usize, seen: &mut SeenIds) -> Result<()> {
        let loc = || self.location(Some(n));
        let key = match self {
            Self::Lease => "eventId",
            Self::Coordination(_) => "transactionId",
            Self::Notification => "recordId",
        };
        let id = string(row, key)?;
        if !seen.insert(id)? {
            let (code, message) = match self {
                Self::Lease => ("DUPLICATE_EVENT_ID", format!("Duplicate lease event {id}")),
                Self::Coordination(_) => (
                    "DUPLICATE_TRANSACTION_ID",
                    format!("Duplicate worker coordination transaction {id}"),
                ),
                Self::Notification => (
                    "DUPLICATE_RECORD_ID",
                    "Duplicate notification record ID".to_owned(),
                ),
            };
            return Err(StoreError::diagnostic(code, message + &loc(), Some(n)));
        }
        Ok(())
    }
}

use super::lines::{Version, committed_file_lines, version};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::os::unix::fs::FileExt;

/// Private progress of one read projection. The owner takes the entire
/// projection out of its cache before advancing. On ANY error both the fold
/// and this cursor (including transaction IDs) must be discarded together.
#[derive(Default)]
pub(crate) struct CoordinationCursor {
    seen: SeenIds,
    stamp: Option<Version>,
    hash: Sha256,
    lines: usize,
    torn: bool,
}

impl CoordinationCursor {
    /// The startup writer has already validated this transaction. Keep a
    /// separate ID set so the two folds can advance independently thereafter.
    pub(crate) fn observe(&mut self, row: &Value) -> Result<()> {
        if !self.seen.insert(string(row, "transactionId")?)? {
            return Err(super::corrupt());
        }
        self.lines += 1;
        Ok(())
    }

    pub(crate) fn seal(&mut self, snapshot: &super::JournalSnapshot, digest: Option<Sha256>) {
        if let Some(hash) = digest {
            self.hash = hash;
            self.stamp = snapshot.version();
            self.torn = snapshot.has_tail();
        }
    }

    fn resumes(&self, file: &File, before: Version) -> Result<bool> {
        let Some(old) = self.stamp else {
            return Ok(false);
        };
        // Allow the exact validated stamp or same-inode growth (an append
        // changes timestamps). In both cases verify EVERY old byte and
        // require exact stamp equality around each scan.
        let grew = old.dev == before.dev && old.ino == before.ino && old.size < before.size;
        if self.torn || (old != before && !grew) {
            return Ok(false);
        }
        let mut buf = vec![0; 256 * 1024];
        let mut pos = 0;
        let mut hash = Sha256::new();
        while pos < old.size {
            let count = (old.size - pos).min(buf.len() as u64) as usize;
            let n = file.read_at(&mut buf[..count], pos)?;
            if n == 0 {
                return Ok(false);
            }
            hash.update(&buf[..n]);
            pos += n as u64;
        }
        Ok(hash.finalize() == self.hash.clone().finalize())
    }

    pub(crate) fn refresh<T>(
        path: &Path,
        mut prior: Option<(Self, T)>,
        new: impl Fn() -> Result<T>,
        mut fold: impl FnMut(&mut T, Value) -> Result<()>,
    ) -> Result<(Self, T)> {
        if let Some(selection) = super::coordination_write::sqlite::selected(path)? {
            // SQL validates the whole generation, including unique transaction
            // IDs. There is no resumable JSONL prefix or second ID set to keep.
            drop(prior);
            let db = selection.reader(path)?;
            let mut state = new()?;
            db.validate_rows(|_, _, mut row| {
                jsjson::discard(row["receipts"].take());
                fold(&mut state, row.into_value())
            })?;
            return Ok((Self::default(), state));
        }
        for _ in 0..3 {
            let Some(file) = super::files::optional(File::open(path))? else {
                return Ok((Self::default(), new()?));
            };
            let before = Version::from(file.metadata()?);
            let (mut cursor, mut state) = match prior.take() {
                Some((cursor, state)) if cursor.resumes(&file, before)? => (cursor, state),
                _ => (Self::default(), new()?),
            };
            let result = cursor.scan(path, &file, before, |row| fold(&mut state, row));
            if before == Version::from(file.metadata()?) && version(path)? == Some(before) {
                result?;
                cursor.stamp = Some(before);
                return Ok((cursor, state));
            }
        }
        Err(StoreError::Changed("Journal changed during validation"))
    }

    fn scan(
        &mut self,
        path: &Path,
        file: &File,
        before: Version,
        mut fold: impl FnMut(Value) -> Result<()>,
    ) -> Result<()> {
        let log = Log::Coordination(path);
        let offset = self.stamp.map_or(0, |v| v.size);
        let mut number = self.lines;
        let mut consume = |row: Result<Value>| {
            let row = row?;
            self.lines += 1;
            log.remember(&row, self.lines, &mut self.seen)?;
            fold(row)
        };
        let mut scan = |visit: &mut dyn FnMut(&str, usize) -> Result<()>| {
            committed_file_lines(
                file,
                offset,
                Some(before.size),
                |chunk| self.hash.update(chunk),
                |line, _, _| {
                    number += 1;
                    visit(line, number)
                },
                |_| Ok(()),
            )
        };
        let boundary = if before.size - offset < 4 * 1024 * 1024 {
            scan(&mut |line, n| consume(log.projection_row(line, n)))?
        } else {
            log.parallel(scan, consume)?
        };
        self.torn = boundary.tail_bytes != 0;
        Ok(())
    }
}

type Batch = Vec<(String, usize)>;
impl Log<'_> {
    fn projection_row(&self, line: &str, n: usize) -> Result<Value> {
        let mut row = self.parse_record(line, n)?;
        // These results can have unbounded depth. Discard even on the
        // parallel path before putting any validated row in an output queue.
        jsjson::discard(row["receipts"].take());
        Ok(row.into_value())
    }

    // At most one outstanding batch per reader. No scratch journal copies,
    // second JSON parse, or fallback through a materialized replay on error.
    fn parallel<T>(
        &self,
        scan: impl FnOnce(&mut dyn FnMut(&str, usize) -> Result<()>) -> Result<T>,
        mut consume: impl FnMut(Result<Value>) -> Result<()>,
    ) -> Result<T> {
        use std::{sync::mpsc::sync_channel, thread};
        let width = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4);
        let stopped = || StoreError::Invalid("Coordination reader stopped");
        thread::scope(|scope| {
            let mut readers = Vec::new();
            for _ in 0..width {
                let (send, input) = sync_channel::<Batch>(1);
                let (output, receive) = sync_channel(1);
                thread::Builder::new().spawn_scoped(scope, move || {
                    for lines in input {
                        let decoded: Vec<_> = lines
                            .into_iter()
                            .map(|(line, n)| self.projection_row(&line, n))
                            .collect();
                        if output.send(decoded).is_err() {
                            break;
                        }
                    }
                })?;
                readers.push((send, receive));
            }
            let mut issued = 0;
            let mut submit = |batch| -> Result<()> {
                let (send, receive) = &readers[issued % width];
                if issued >= width {
                    receive
                        .recv()
                        .map_err(|_| stopped())?
                        .into_iter()
                        .try_for_each(&mut consume)?;
                }
                send.send(batch).map_err(|_| stopped())?;
                issued += 1;
                Ok(())
            };
            let mut bytes = 0;
            let mut batch = Vec::new();
            let result = scan(&mut |line, n| {
                batch.push((line.to_owned(), n));
                bytes += line.len() + 1;
                if bytes >= 128 * 1024 {
                    submit(std::mem::take(&mut batch))?;
                    bytes = 0;
                }
                Ok(())
            })?;
            if !batch.is_empty() {
                submit(batch)?
            }
            for i in issued.saturating_sub(width)..issued {
                readers[i % width]
                    .1
                    .recv()
                    .map_err(|_| stopped())?
                    .into_iter()
                    .try_for_each(&mut consume)?;
            }
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, io::Write};

    #[test]
    fn projection_cursor_matches_typescript_coordination_diagnostics() -> Result<()> {
        let cases = jsjson::document(include_str!("../../tests/fixtures/store/ts/expected.json"))?;
        let root = tempfile::tempdir()?;
        let path = crate::store::WorkerCoordinationStore::new(root.path()).path;
        fs::create_dir(path.parent().unwrap())?;
        let mut count = 0;
        for case in cases["failures"].as_array().unwrap() {
            if !case["relative"].as_str().unwrap().contains("coordination") {
                continue;
            }
            count += 1;
            fs::write(&path, case["body"].as_str().unwrap())?;
            match CoordinationCursor::refresh(&path, None, || Ok(()), |_, _| Ok(())) {
                Ok(_) => assert_eq!(case["code"], "OK"),
                Err(err) => {
                    assert_eq!(err.code(), case["code"]);
                    assert_eq!(json!(err.line()), case["line"]);
                    assert_eq!(
                        err.to_string(),
                        case["message"]
                            .as_str()
                            .unwrap()
                            .replace("<state>", &root.path().to_string_lossy())
                    );
                }
            }
        }
        assert!(count >= 10);
        Ok(())
    }

    #[test]
    fn replaced_descriptor_is_retried_without_publishing_partial_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("journal");
        let replacement = dir.path().join("next");
        let write = |path: &Path| -> Result<String> {
            let id = uuid::Uuid::new_v4().to_string();
            let row = json!({"schemaVersion":1,"recordType":"worker-coordination.transaction",
                "transactionId":id,"persistedAt":"2026-01-01T00:00:00Z"});
            let mut file = File::create(path)?;
            writeln!(file, "{}", jsjson::stringify(&row)?)?;
            file.sync_all()?;
            Ok(id)
        };
        let original = write(&path)?;
        let next = write(&replacement)?;
        let (_, ids) = CoordinationCursor::refresh(
            &path,
            None,
            || Ok(Vec::new()),
            |ids, mut row| {
                if row["transactionId"] == original {
                    fs::rename(&replacement, &path)?
                }
                ids.push(row["transactionId"].take());
                Ok(())
            },
        )?;
        assert_eq!(ids, vec![Value::from(next)]);
        let mut attempts = 0;
        let result = CoordinationCursor::refresh(
            &path,
            None,
            || Ok(()),
            |_, _| {
                attempts += 1;
                write(&replacement)?;
                fs::rename(&replacement, &path)?;
                Ok(())
            },
        );
        assert_eq!(result.err().unwrap().code(), "JOURNAL_CHANGED");
        assert_eq!(attempts, 3);
        Ok(())
    }
}
