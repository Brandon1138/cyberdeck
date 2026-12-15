//! One validated fold per registry. Only current custody belongs in RAM.
//! Activity needs every audit but just five fields, and agents need only
//! the public report and its filters. Keep those bytes in private SQLite.
use super::{Result, StoreError, text};
use crate::jsjson;
use crate::projection::agents::{compact, pinned};
use crate::store::{
    WorkerCoordinationState, WorkerCoordinationStore, coordination::CoordinationCursor,
};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use uuid::Uuid;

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

const FEED_EVENT_FIELDS: [&str; 14] = [
    "eventId",
    "ordinal",
    "workerId",
    "taskId",
    "waveId",
    "sequence",
    "kind",
    "severity",
    "interventionRequired",
    "summary",
    "continuation",
    "recommendedAction",
    "timestamp",
    "state",
];

pub(in crate::projection) struct History {
    pub state: WorkerCoordinationState,
    pub db: Connection,
    cursor: CoordinationCursor,
    subjects: HashMap<String, usize>,
    live: HashMap<String, usize>,
    handoffs: HashMap<String, usize>,
}

fn upsert(index: &mut HashMap<String, usize>, rows: &mut Vec<Value>, id: String, row: Value) {
    let pos = *index.entry(id).or_insert(rows.len());
    if pos == rows.len() {
        rows.push(row)
    } else {
        rows[pos] = row
    }
}

fn retain(row: &mut Value, keys: &[&str]) {
    if let Some(fields) = row.as_object_mut() {
        fields.retain(|k, _| keys.contains(&k.as_str()));
    }
}

impl History {
    fn new() -> Result<Self> {
        let db = Connection::open("")?;
        db.execute_batch(
            "PRAGMA cache_size=-2048; PRAGMA temp_store=FILE;
            PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
            CREATE TABLE audits(body TEXT NOT NULL);
            CREATE TABLE events(id TEXT UNIQUE, ordinal INTEGER, worker TEXT,
                active INTEGER, pinned INTEGER, wave TEXT, kind TEXT, severity TEXT,
                page TEXT, activity TEXT, feed TEXT);
            CREATE INDEX ordering ON events(ordinal);
            CREATE TABLE pending(worker TEXT, correlation TEXT,
                PRIMARY KEY(worker,correlation)) WITHOUT ROWID;
            BEGIN",
        )?;
        Ok(Self {
            state: Default::default(),
            db,
            cursor: Default::default(),
            subjects: Default::default(),
            live: Default::default(),
            handoffs: Default::default(),
        })
    }

    #[cfg(test)]
    pub fn open(root: &Path) -> Result<Self> {
        Self::refresh(root, None)
    }

    pub fn refresh(root: &Path, prior: Option<Self>) -> Result<Self> {
        let store = WorkerCoordinationStore::new(root);
        let prior = prior.map(|mut history| (std::mem::take(&mut history.cursor), history));
        let (cursor, mut history) =
            CoordinationCursor::refresh(&store.path, prior, Self::new, Self::fold)?;
        history.cursor = cursor;
        Ok(history)
    }

    fn fold(&mut self, mut row: Value) -> Result<()> {
        let mut take = |key: &str| match row[key].take() {
            Value::Array(entries) => entries,
            _ => Vec::new(), // validated defaults
        };
        for mut s in take("subjects") {
            retain(
                &mut s,
                &[
                    "subjectId",
                    "subjectKind",
                    "origin",
                    "lease",
                    "resources",
                    "lifecycle",
                    "budget",
                    "decisionGate",
                ],
            );
            retain(&mut s["lease"], &["controller", "state", "expiresAt"]);
            retain(&mut s["resources"], &["sessionId", "worktreePath"]);
            upsert(
                &mut self.subjects,
                &mut self.state.subjects,
                text(&s["subjectId"]).into(),
                s,
            );
        }
        for item in take("liveness") {
            upsert(
                &mut self.live,
                &mut self.state.liveness,
                text(&item["controller"]["controllerId"]).into(),
                item,
            );
        }
        for mut item in take("handoffs") {
            if item["state"] != "pending" {
                retain(
                    &mut item,
                    &[
                        "handoffId",
                        "manifest",
                        "state",
                        "issuedBy",
                        "issuedAt",
                        "recipient",
                        "acknowledgedAt",
                        "consumedAt",
                    ],
                );
                if let Some(rows) = item["manifest"].as_array_mut() {
                    for entry in rows {
                        retain(entry, &["workerId"])
                    }
                }
            }
            upsert(
                &mut self.handoffs,
                &mut self.state.handoffs,
                text(&item["handoffId"]).into(),
                item,
            );
        }
        for c in take("checkpoints") {
            let sql = if c["state"] == "pending" {
                "INSERT OR IGNORE INTO pending VALUES (?,?)"
            } else {
                "DELETE FROM pending WHERE worker=? AND correlation=?"
            };
            self.db
                .prepare_cached(sql)?
                .execute([text(&c["workerId"]), text(&c["correlationId"])])?;
        }
        for mut a in take("audits") {
            retain(
                &mut a,
                &["auditId", "operation", "actor", "subjectId", "occurredAt"],
            );
            self.db
                .prepare_cached("INSERT INTO audits VALUES (?)")?
                .execute([jsjson::stringify(&a)?])?;
        }
        for e in take("events") {
            // UPSERT preserves the first rowid even when the ordinal changes.
            // TS sorts a Map stably by latest ordinal, then first insertion.
            let page = jsjson::stringify(&compact(&e))?;
            // The notification feed (p2-notify) needs these uncompacted fields.
            let mut feed = serde_json::Map::new();
            for key in FEED_EVENT_FIELDS {
                if let Some(v) = e.get(key) {
                    feed.insert(key.into(), v.clone());
                }
            }
            let mut report = serde_json::Map::new();
            for key in [
                "workerId",
                "eventId",
                "timestamp",
                "submissionHash",
                "controllerLeaseVersion",
                "state",
                "resolvedBy",
                "resolvedAt",
            ] {
                if let Some(v) = e.get(key) {
                    report.insert(key.into(), v.clone());
                }
            }
            self.db
                .prepare_cached(
                    "INSERT INTO events VALUES (?,?,?,?,?,?,?,?,?,?,?)
                 ON CONFLICT(id) DO UPDATE SET ordinal=excluded.ordinal, worker=excluded.worker,
                 active=excluded.active, pinned=excluded.pinned, wave=excluded.wave,
                 kind=excluded.kind, severity=excluded.severity, page=excluded.page,
                 activity=excluded.activity, feed=excluded.feed",
                )?
                .execute(params![
                    text(&e["eventId"]),
                    e["ordinal"].as_u64(),
                    text(&e["workerId"]),
                    e["state"] == "active",
                    pinned(&e),
                    e["waveId"].as_str(),
                    text(&e["kind"]),
                    text(&e["severity"]),
                    page,
                    jsjson::stringify(&Value::Object(report))?,
                    jsjson::stringify(&Value::Object(feed))?
                ])?;
        }
        Ok(())
    }

    fn visit(&self, sql: &str, mut visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
        let mut query = self.db.prepare(sql)?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let entry = jsjson::document(&row.get::<_, String>(0)?)?;
            visit(&entry)?;
        }
        Ok(())
    }

    pub fn audits(&self, mut visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
        self.visit("SELECT body FROM audits ORDER BY rowid", &mut visit)?;
        self.state.audits.iter().try_for_each(visit)
    }

    pub fn events(&self, visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
        self.visit("SELECT activity FROM events ORDER BY ordinal,rowid", visit)
    }

    /// Latest events with the fields the notification feed captures.
    pub fn feed_events(&self, visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
        self.visit("SELECT feed FROM events ORDER BY ordinal,rowid", visit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsjson::Js;
    use crate::projection::sessions::activity::project;
    use std::io::Write;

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
        // Repeated reports update in place. Preserve the torn suffix.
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
        let mut full = store.replay_copy().unwrap();
        full.discard_receipts();
        let mut large = body.clone();
        large.resize(4 * 1024 * 1024 + 1, b'x');
        fs::write(&store.path, &large).unwrap();
        let chunked = History::open(root.path()).unwrap();
        assert!(regular.state.audits.is_empty());
        assert!(regular.state.events.is_empty());
        assert!(regular.state.receipts.is_empty());
        assert!(
            full.events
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
        let ids = |rows: &[Value]| {
            rows.iter()
                .map(|r| r["eventId"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&full.events), ids(&events));
        let mut query = chunked
            .db
            .prepare("SELECT page FROM events ORDER BY ordinal,rowid")
            .unwrap();
        let pages = query
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| jsjson::parse(&r.unwrap()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(pages, full.events.iter().map(compact).collect::<Vec<_>>());
        let mut audits = vec![];
        regular
            .audits(|a| {
                audits.push(a["auditId"].clone());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            audits,
            full.audits
                .iter()
                .map(|a| a["auditId"].clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(projected(&regular), projected(&chunked));
        let committed =
            std::str::from_utf8(&body[..=body.iter().rposition(|b| *b == b'\n').unwrap()]).unwrap();
        fs::write(
            &store.path,
            format!(
                "{committed}{}\ninvalid\n{}",
                committed.lines().next().unwrap(),
                "x".repeat(4 * 1024 * 1024)
            ),
        )
        .unwrap();
        let expected = store.replay_copy().unwrap_err();
        let err = History::open(root.path()).err().unwrap();
        assert_eq!(err.to_string(), expected.to_string());
        assert_eq!(err.code(), expected.code());
        assert_eq!(err.line(), expected.line());
        assert_eq!(err.code(), "DUPLICATE_TRANSACTION_ID");
    }

    fn transaction() -> String {
        format!(
            r#"{{"schemaVersion":1,"recordType":"worker-coordination.transaction","transactionId":"{}","persistedAt":"2026-01-01T00:00:00Z"}}"#,
            Uuid::new_v4()
        )
    }

    fn append(path: &Path, line: &str) {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
        file.sync_all().unwrap();
    }

    #[test]
    fn suffix_requires_verified_prefix_and_keeps_absolute_lines_and_seen_ids() {
        let root = tempfile::tempdir().unwrap();
        let path = WorkerCoordinationStore::new(root.path()).path;
        fs::create_dir(path.parent().unwrap()).unwrap();
        let first = transaction();
        append(&path, &first);
        let history = History::open(root.path()).unwrap();
        // This temporary table is a probe of actual reuse, independent of
        // timings. A new full fold necessarily gets a new private database.
        history
            .db
            .execute_batch("CREATE TABLE probe(id INTEGER)")
            .unwrap();
        append(&path, &transaction());
        let history = History::refresh(root.path(), Some(history)).unwrap();
        history.db.prepare("SELECT * FROM probe").unwrap();
        append(&path, &first);
        let err = History::refresh(root.path(), Some(history)).err().unwrap();
        assert_eq!(err.line(), Some(3));
        assert_eq!(err.code(), "DUPLICATE_TRANSACTION_ID");
        let expected = WorkerCoordinationStore::new(root.path())
            .replay_copy()
            .unwrap_err();
        assert_eq!(err.to_string(), expected.to_string());
    }

    #[test]
    fn replacement_overwrite_and_torn_tail_cannot_reuse_prefix() {
        let root = tempfile::tempdir().unwrap();
        let path = WorkerCoordinationStore::new(root.path()).path;
        fs::create_dir(path.parent().unwrap()).unwrap();
        for case in ["inode", "overwrite", "torn", "same-size", "truncated"] {
            let first = transaction();
            let second = transaction();
            let mut initial = format!("{first}\n");
            if case == "torn" {
                initial.push_str(&second)
            }
            fs::write(&path, &initial).unwrap();
            let history = History::open(root.path()).unwrap();
            history
                .db
                .execute_batch("CREATE TABLE probe(id INTEGER)")
                .unwrap();
            match case {
                "inode" => {
                    let replacement = root.path().join("replacement");
                    fs::write(&replacement, format!("{first}\n{second}\n")).unwrap();
                    fs::rename(replacement, &path).unwrap();
                }
                "overwrite" => fs::write(&path, format!("{second}\n{first}\n")).unwrap(),
                "same-size" => fs::write(&path, format!("{second}\n")).unwrap(),
                "truncated" => fs::write(&path, "").unwrap(),
                _ => append(&path, ""),
            }
            let history = History::refresh(root.path(), Some(history)).unwrap();
            assert!(history.db.prepare("SELECT * FROM probe").is_err(), "{case}");
            append(&path, &second);
            let result = History::refresh(root.path(), Some(history));
            if case == "truncated" {
                assert!(result.is_ok());
                continue;
            }
            let e = result.err().unwrap();
            assert_eq!(e.code(), "DUPLICATE_TRANSACTION_ID");
            assert_eq!(e.line(), Some(if case == "same-size" { 2 } else { 3 }));
        }
    }

    #[test]
    fn rejected_suffix_uses_absolute_diagnostics_even_for_discarded_fields() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerCoordinationStore::new(root.path());
        fs::create_dir(store.path.parent().unwrap()).unwrap();
        for bad in [
            " ",
            "{bad",
            r#"{"receipts":[{"result":{"schemaVersion":8}}]}"#,
            r#"{"subjects":[]}"#,
        ] {
            fs::write(&store.path, format!("{}\n", transaction())).unwrap();
            let history = History::open(root.path()).unwrap();
            append(&store.path, bad);
            let err = History::refresh(root.path(), Some(history)).err().unwrap();
            let expected = store.replay_copy().unwrap_err();
            assert_eq!(err.code(), expected.code());
            assert_eq!(err.line(), Some(2));
            assert_eq!(err.to_string(), expected.to_string());
        }
    }
}
