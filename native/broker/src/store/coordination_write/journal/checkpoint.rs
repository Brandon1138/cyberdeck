//! Lossless checkpoint. Every transaction, receipt and audit survives. Retain
//! all snapshots for a key in its *first and last transactions* (Map ordering).
use crate::{
    jsjson::{self, Document},
    store::{
        self, Result, StoreError, files,
        lines::{Version, version},
        replay::Log,
        seen_ids::SeenIds,
        wire,
    },
};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const THRESHOLD: u64 = 64 * 1024 * 1024;

pub(super) struct Policy {
    pub(super) next: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self { next: THRESHOLD }
    }
}

impl Policy {
    // Returns whether maintenance might have changed the authority's version.
    pub(super) fn consider(&mut self, path: &Path, retained: u64) -> bool {
        match self.attempt(path, retained) {
            Ok(attempted) => attempted,
            Err(error) => {
                tracing::warn!(path = %path.display(), code = error.code(),
                    "Worker coordination checkpoint failed");
                true
            }
        }
    }

    fn attempt(&mut self, path: &Path, retained: u64) -> Result<bool> {
        let Some(info) = version(path)? else {
            return Ok(false);
        };
        if info.size < self.next {
            return Ok(false);
        }
        self.next = info.size.saturating_mul(2);
        if !below_threshold(retained, info.size) {
            return Ok(false);
        }
        if let Some(size) = compact(path)? {
            self.next = THRESHOLD.max(size.saturating_mul(2));
        }
        Ok(true)
    }
}

fn below_threshold(bytes: u64, source: u64) -> bool {
    u128::from(bytes) * 4 < u128::from(source) * 3
}

const FIELDS: [&str; 5] = ["subjects", "events", "checkpoints", "liveness", "handoffs"];

fn key(field: &str, item: &Value) -> Result<String> {
    let id = match field {
        "subjects" => store::string(item, "subjectId")?,
        "events" => store::string(item, "eventId")?,
        "checkpoints" => {
            return Ok(format!(
                "{field}:{}\0{}",
                store::string(item, "workerId")?,
                store::string(item, "correlationId")?
            ));
        }
        "liveness" => store::string(&item["controller"], "controllerId")?,
        "handoffs" => store::string(item, "handoffId")?,
        _ => return Err(store::corrupt()),
    };
    Ok(format!("{field}:{id}"))
}

// Transaction IDs are unique, so line numbers suffice as compact identities.
type Bounds = HashMap<String, (usize, usize)>;

fn bounds(path: &Path) -> Result<Bounds> {
    let mut ids = SeenIds::default();
    let mut spans = Bounds::new();
    store::complete_jsonl_lines(path, |line, n| {
        let row = Document(Log::Coordination(path).record(line, n, &mut ids)?);
        for field in FIELDS {
            for entry in store::list(&row, field) {
                spans.entry(key(field, entry)?).or_insert((n, n)).1 = n;
            }
        }
        Ok(())
    })?;
    Ok(spans)
}

fn write_candidate(path: &Path, mut output: File, spans: &Bounds) -> Result<()> {
    let mut batch = Vec::new();
    store::complete_jsonl_lines(path, |line, n| {
        let raw = jsjson::document(line)?;
        let mut row = Document(wire::parse("coordination", &raw)?);
        for field in FIELDS {
            let entries = row[field].as_array_mut().ok_or_else(store::corrupt)?;
            let mut selected = Vec::new();
            for entry in entries.drain(..) {
                let &(first, last) = spans.get(&key(field, &entry)?).ok_or(StoreError::Changed(
                    "Worker coordination journal changed during checkpoint",
                ))?;
                if first == n || last == n {
                    selected.push(entry);
                }
            }
            *entries = selected;
        }
        batch.extend(wire::line(&row)?);
        if batch.len() >= 1024 * 1024 {
            output.write_all(&batch)?;
            batch.clear();
        }
        Ok(())
    })?;
    output.write_all(&batch)?;
    files::sync_and_close(output)
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{}.{suffix}", Uuid::new_v4()));
    name.into()
}

fn compact(path: &Path) -> Result<Option<u64>> {
    let source = File::open(path)?;
    // chmod updates ctime even when the mode is unchanged, and a changed
    // version makes the writer re-parse the whole journal after a checkpoint
    // that wrote nothing. The resulting mode is identical either way.
    if source.metadata()?.permissions().mode() & 0o7777 != 0o600 {
        source.set_permissions(Permissions::from_mode(0o600))?;
    }
    files::close(source)?;
    let before = Version::from(fs::metadata(path)?);
    let spans = bounds(path)?;
    let dir = path.parent().ok_or_else(store::corrupt)?;
    files::ensure_private_directory(dir)?;
    let temporary = sibling(path, "checkpoint");
    let archive = sibling(path, "archive");
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        write_candidate(path, file, &spans)?;
        if Some(before) != version(path)? {
            return Err(StoreError::Changed(
                "Worker coordination journal changed during checkpoint",
            ));
        }
        let size = fs::metadata(&temporary)?.len();
        if !below_threshold(size, before.size) {
            return Ok(None);
        }
        fs::hard_link(path, archive)?;
        let directory = File::open(dir)?;
        directory.sync_all()?;
        fs::rename(&temporary, path)?;
        files::sync_and_close(directory)?;
        Ok(Some(size))
    })();
    files::optional(fs::remove_file(temporary))?;
    result
}
