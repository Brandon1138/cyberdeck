//! Fleet needs current custody, whereas activity also needs every audit.
//! Share one recovery until activity and agent events have indexed it,
//! and keep the JSON object expansion of a large journal bounded. R2's public
//! immutable replay takes a file, so feed it whole transactions in batches.
use super::{Result, StoreError, text};
use crate::jsjson::{self, Js};
use crate::store::{WorkerCoordinationState, WorkerCoordinationStore, complete_jsonl_lines};
use indexmap::IndexMap;
use rusqlite::{Connection, params};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const SPILL_AFTER: u64 = 4 * 1024 * 1024;
const BATCH: usize = 2 * 1024 * 1024;

pub(super) struct Scratch(pub PathBuf);
impl Scratch {
    pub fn new(root: &Path) -> Result<Self> {
        let temp = std::env::temp_dir().canonicalize()?;
        if temp.starts_with(root) || root.canonicalize().is_ok_and(|r| temp.starts_with(r)) {
            return Err(StoreError::Invalid("Projection scratch overlaps state"));
        }
        let path = temp.join(format!("cd-projection-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(in crate::projection) struct History {
    pub state: WorkerCoordinationState,
    spill: Option<Connection>,
}

// Even discarded batches can own unbounded receipt.result trees.
fn replay(store: &WorkerCoordinationStore) -> Result<WorkerCoordinationState> {
    let mut state = store.replay_copy()?;
    state.discard_receipts();
    for subject in &mut state.subjects {
        if let Some(fields) = subject["lease"].as_object_mut() {
            fields.shift_remove("tokenHash");
        }
    }
    Ok(state)
}

impl History {
    pub fn open(root: &Path) -> Result<Self> {
        let store = WorkerCoordinationStore::new(root);
        match fs::metadata(&store.path) {
            Ok(m) if m.len() > SPILL_AFTER => Self::batched(root, &store, BATCH),
            _ => Ok(Self {
                state: replay(&store)?,
                spill: None,
            }),
        }
    }

    fn batched(root: &Path, store: &WorkerCoordinationStore, limit: usize) -> Result<Self> {
        let scratch = Scratch::new(root)?;
        let mut batch = Batch::new()?;
        let result = batch.replay(&scratch.0, &store.path, limit);
        if let Err(error) = result {
            // The original store owns diagnostics (including absolute path and
            // line numbers). Never publish a partial recovery or a scratch path.
            if matches!(error, StoreError::Io(_) | StoreError::Sqlite(_)) {
                return Err(error);
            }
            drop(batch);
            return Ok(Self {
                state: replay(store)?,
                spill: None,
            });
        }
        batch.db.execute_batch("DROP TABLE seen; COMMIT")?;
        Ok(Self {
            state: WorkerCoordinationState {
                subjects: batch.subjects.into_values().collect(),
                liveness: batch.liveness.into_values().collect(),
                checkpoints: batch.checkpoints.into_values().collect(),
                handoffs: batch.handoffs.into_values().collect(),
                ..Default::default()
            },
            spill: Some(batch.db),
        })
    }

    fn visit(
        &self,
        sql: &str,
        rest: &[Value],
        mut visit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        if let Some(db) = &self.spill {
            let mut query = db.prepare(sql)?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let bytes = row
                    .get_ref(0)?
                    .as_blob()
                    .map_err(|_| StoreError::Invalid("Invalid activity history"))?;
                let entry = jsjson::document(&String::from_utf8_lossy(bytes))?;
                visit(&entry)?;
            }
        }
        rest.iter().try_for_each(visit)
    }

    pub fn audits(&self, visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
        // Legacy registrations are appended after all recovered audits.
        self.visit(
            "SELECT body FROM audits ORDER BY rowid",
            &self.state.audits,
            visit,
        )
    }
    pub fn events(&self, visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
        self.visit(
            "SELECT body FROM events ORDER BY ordinal, rowid",
            &self.state.events,
            visit,
        )
    }
}

struct Identity {
    transaction: String,
    events: Vec<String>,
}

impl Identity {
    fn read(line: &str) -> Result<Self> {
        // R2 has validated this transaction. Preserve the *original* first
        // appearances, not the ordinal-sorted order in the folded batch.
        let row = jsjson::document(line)?;
        Ok(Self {
            transaction: text(&row["transactionId"]).to_owned(),
            events: super::rows(&row["events"])
                .iter()
                .map(|e| text(&e["eventId"]).to_owned())
                .collect(),
        })
    }
}

struct Decoded {
    state: WorkerCoordinationState,
    identities: Vec<Identity>,
}

impl Decoded {
    fn read(store: &WorkerCoordinationStore, data: &str) -> Result<Self> {
        use std::io::Write;
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&store.path)?
            .write_all(data.as_bytes())?;
        let state = replay(store)?;
        let identities = data.lines().map(Identity::read).collect::<Result<_>>()?;
        Ok(Self { state, identities })
    }
}

struct Batch {
    db: Connection,
    subjects: IndexMap<String, Value>,
    liveness: IndexMap<String, Value>,
    checkpoints: IndexMap<(String, String), Value>,
    handoffs: IndexMap<String, Value>,
}

impl Batch {
    fn new() -> Result<Self> {
        let db = Connection::open("")?;
        db.execute_batch(
            "PRAGMA cache_size=-2048; PRAGMA temp_store=FILE;
            PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
            CREATE TABLE seen(id TEXT PRIMARY KEY) WITHOUT ROWID;
            CREATE TABLE audits(body BLOB NOT NULL);
            CREATE TABLE events(id TEXT UNIQUE, ordinal INTEGER, body BLOB);
            CREATE INDEX ordering ON events(ordinal);
            BEGIN",
        )?;
        Ok(Self {
            db,
            subjects: IndexMap::new(),
            liveness: IndexMap::new(),
            checkpoints: IndexMap::new(),
            handoffs: IndexMap::new(),
        })
    }

    // Validate independent slices concurrently but always commit in file
    // order. Each reader owns a private file and at most one outstanding
    // slice. Split the buffering budget across readers, not per reader.
    fn replay(&mut self, scratch: &Path, path: &Path, limit: usize) -> Result<()> {
        use std::sync::mpsc::sync_channel;
        use std::thread;
        let width = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4);
        let stopped = || StoreError::Invalid("Coordination reader stopped");
        thread::scope(|scope| {
            let mut readers = Vec::new();
            for index in 0..width {
                let root = scratch.join(index.to_string());
                fs::create_dir_all(root.join("orchestration"))?;
                let (send, input) = sync_channel::<String>(1);
                let (output, receive) = sync_channel(1);
                thread::Builder::new().spawn_scoped(scope, move || {
                    let store = WorkerCoordinationStore::new(&root);
                    for data in input {
                        if output.send(Decoded::read(&store, &data)).is_err() {
                            break;
                        }
                    }
                })?;
                readers.push((send, receive));
            }
            let mut issued = 0usize;
            let mut submit = |data| -> Result<()> {
                let (send, receive) = &readers[issued % width];
                if issued >= width {
                    self.fold(receive.recv().map_err(|_| stopped())??)?;
                }
                send.send(data).map_err(|_| stopped())?;
                issued += 1;
                Ok(())
            };
            let mut buffer = String::new();
            complete_jsonl_lines(path, |line, _| {
                buffer.push_str(line);
                buffer.push('\n');
                if buffer.len() >= limit.div_ceil(width) {
                    submit(std::mem::take(&mut buffer))?;
                }
                Ok(())
            })?;
            if !buffer.is_empty() {
                submit(buffer)?
            }
            for i in issued.saturating_sub(width)..issued {
                self.fold(readers[i % width].1.recv().map_err(|_| stopped())??)?;
            }
            Ok(())
        })
    }

    fn fold(&mut self, Decoded { state, identities }: Decoded) -> Result<()> {
        // R2 checks the full envelopes and nested versions. Two properties
        // cross batch boundaries: transaction uniqueness and first insertion
        // order for reports whose latest ordinals tie.
        let mut seen = self
            .db
            .prepare_cached("INSERT OR IGNORE INTO seen VALUES (?)")?;
        let mut order = self
            .db
            .prepare_cached("INSERT OR IGNORE INTO events(id) VALUES (?)")?;
        for identity in identities {
            if seen.execute([identity.transaction])? == 0 {
                return Err(StoreError::Invalid("DUPLICATE_TRANSACTION_ID"));
            }
            for event in identity.events {
                order.execute([event])?;
            }
        }
        for item in state.subjects {
            self.subjects.insert(text(&item["subjectId"]).into(), item);
        }
        for item in state.liveness {
            self.liveness
                .insert(text(&item["controller"]["controllerId"]).into(), item);
        }
        for item in state.checkpoints {
            self.checkpoints.insert(
                (
                    text(&item["workerId"]).to_owned(),
                    text(&item["correlationId"]).to_owned(),
                ),
                item,
            );
        }
        for item in state.handoffs {
            self.handoffs.insert(text(&item["handoffId"]).into(), item);
        }
        let mut append = self.db.prepare_cached("INSERT INTO audits VALUES (?)")?;
        for mut a in state.audits {
            if let Some(fields) = a.as_object_mut() {
                fields.retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "auditId" | "operation" | "actor" | "subjectId" | "occurredAt"
                    )
                });
            }
            append.execute([jsjson::to_vec(&Js(&a))?])?;
        }
        let mut update = self
            .db
            .prepare_cached("UPDATE events SET ordinal=?, body=? WHERE id=?")?;
        // Agent pages also consume these records, including summaries, facts
        // and visibility fields. Keep the validated event on disk until both
        // projections have consumed it.
        for e in state.events {
            if update.execute(params![
                e["ordinal"].as_u64(),
                jsjson::to_vec(&Js(&e))?,
                text(&e["eventId"])
            ])? != 1
            {
                return Err(StoreError::Invalid("Invalid event identity"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::sessions::activity::project;

    fn projected(history: &History) -> Vec<Value> {
        let mut events = vec![];
        project(history, |mut event| {
            event["observedAt"] = Value::Null;
            events.push(event);
            Ok(true)
        })
        .unwrap();
        events
    }

    #[test]
    fn spill_preserves_audits_event_order_updates_and_error_location() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerCoordinationStore::new(root.path());
        fs::create_dir(root.path().join("orchestration")).unwrap();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/store/ts/orchestration/worker-coordination-v1.jsonl");
        let mut body = fs::read(path).unwrap();
        // Exercise reuse of all four scratch files and an incomplete final
        // group. Preserve the original torn suffix on the last group.
        let end = body.iter().rposition(|b| *b == b'\n').unwrap() + 1;
        let tail = body.split_off(end);
        let committed = std::str::from_utf8(&body).unwrap().to_owned();
        let mut deep = false;
        for line in committed.lines().cycle().take(12) {
            let mut row = jsjson::document(line).unwrap();
            row["transactionId"] = Uuid::new_v4().to_string().into();
            if !deep && row["receipts"][0].is_object() {
                let body = format!("{}null{}", "[".repeat(8192), "]".repeat(8192));
                row["receipts"][0]["result"] = jsjson::parse(&body).unwrap();
                // Non-scalar UTF-16 must survive both identity extraction
                // and the SQLite event body round trip.
                row["events"][0]["eventId"] = jsjson::from_utf16([0xd800]).into();
                deep = true;
            }
            if let Some(audit) = row
                .get_mut("audits")
                .and_then(Value::as_array_mut)
                .and_then(|a| a.first_mut())
            {
                audit["auditId"] = Uuid::new_v4().to_string().into();
            }
            body.extend(jsjson::to_vec(&Js(&row)).unwrap());
            body.push(b'\n');
        }
        assert!(deep);
        body.extend(tail);
        fs::write(&store.path, &body).unwrap();
        let regular = History::open(root.path()).unwrap();
        let chunked = History::batched(root.path(), &store, 1).unwrap();
        assert!(chunked.spill.is_some());
        assert!(regular.state.receipts.is_empty());
        assert!(
            regular
                .state
                .events
                .iter()
                .any(|e| e["eventId"] == jsjson::from_utf16([0xd800]))
        );
        assert_eq!(regular.state.subjects, chunked.state.subjects);
        assert_eq!(regular.state.liveness, chunked.state.liveness);
        assert_eq!(regular.state.handoffs, chunked.state.handoffs);
        assert_eq!(regular.state.checkpoints, chunked.state.checkpoints);
        let mut events = Vec::new();
        chunked
            .events(|e| {
                events.push(e.clone());
                Ok(())
            })
            .unwrap();
        assert_eq!(regular.state.events, events);
        assert_eq!(projected(&regular), projected(&chunked));
        let committed =
            std::str::from_utf8(&body[..=body.iter().rposition(|b| *b == b'\n').unwrap()]).unwrap();
        fs::write(
            &store.path,
            format!("{committed}{}\n", committed.lines().next().unwrap()),
        )
        .unwrap();
        let expected = store.replay_copy().unwrap_err();
        let err = History::batched(root.path(), &store, 1).err().unwrap();
        assert_eq!(err.to_string(), expected.to_string());
        assert_eq!(err.code(), expected.code());
    }
}
