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

// The fold maintains only counts per worker. Read the current maximum
// through worker_order so replacing even the highest ordinal is exact.
pub(crate) const SUMMARIES: &str =
    "SELECT worker,(SELECT max(ordinal) FROM events WHERE worker=counts.worker),unresolved
     FROM counts ORDER BY worker";

pub(crate) struct History {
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

// The scratch tables keep fixed, ordered subsets of each envelope. Borrow
// nested values while encoding so an audit or event never needs a second tree.
fn encode_fields(row: &Value, keys: &[&str]) -> serde_json::Result<String> {
    struct Fields<'a>(&'a Value, &'a [&'a str]);

    impl serde::Serialize for Fields<'_> {
        fn serialize<S: serde::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let mut map = serializer.serialize_map(None)?;
            for &key in self.1 {
                if let Some(value) = self.0.get(key) {
                    map.serialize_entry(key, &jsjson::Js(value))?;
                }
            }
            map.end()
        }
    }

    String::from_utf8(jsjson::to_vec(&Fields(row, keys))?).map_err(serde::ser::Error::custom)
}

impl History {
    pub(crate) fn new() -> Result<Self> {
        let db = Connection::open("")?;
        db.execute_batch(
            "PRAGMA cache_size=-2048; PRAGMA temp_store=FILE;
            PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
            CREATE TABLE audits(body TEXT NOT NULL);
            CREATE TABLE events(id TEXT UNIQUE, ordinal INTEGER, worker TEXT,
                active INTEGER, pinned INTEGER, wave TEXT, kind TEXT, severity TEXT,
                page TEXT, activity TEXT, feed TEXT);
            CREATE INDEX ordering ON events(ordinal);
            CREATE INDEX worker_order ON events(worker,ordinal);
            CREATE INDEX interventions ON events(worker,ordinal)
                WHERE active=1 AND kind IN ('EXCEPTION','DECISION_REQUEST');
            CREATE TABLE counts(worker TEXT PRIMARY KEY, total INTEGER, unresolved INTEGER) WITHOUT ROWID;
            CREATE TRIGGER count_insert AFTER INSERT ON events BEGIN
                INSERT INTO counts VALUES(new.worker,1,new.active AND new.pinned)
                    ON CONFLICT(worker) DO UPDATE SET total=total+1,
                    unresolved=unresolved+excluded.unresolved;
            END;
            CREATE TRIGGER count_update AFTER UPDATE ON events BEGIN
                UPDATE counts SET total=total-1,unresolved=unresolved-(old.active AND old.pinned)
                    WHERE worker=old.worker;
                DELETE FROM counts WHERE worker=old.worker AND total=0;
                INSERT INTO counts VALUES(new.worker,1,new.active AND new.pinned)
                    ON CONFLICT(worker) DO UPDATE SET total=total+1,
                    unresolved=unresolved+excluded.unresolved;
            END;
            CREATE TRIGGER count_delete AFTER DELETE ON events BEGIN
                UPDATE counts SET total=total-1,unresolved=unresolved-(old.active AND old.pinned)
                    WHERE worker=old.worker;
                DELETE FROM counts WHERE worker=old.worker AND total=0;
            END;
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
            CoordinationCursor::refresh(&store.path, prior, Self::new, |history, row| {
                history.fold(&row)
            })?;
        history.cursor = cursor;
        Ok(history)
    }

    pub(crate) fn startup_row(&mut self, row: &Value) -> Result<()> {
        self.cursor.observe(row)?;
        self.fold(row)
    }

    pub(crate) fn seal(
        &mut self,
        snapshot: &crate::store::JournalSnapshot,
        digest: Option<sha2::Sha256>,
    ) {
        self.cursor.seal(snapshot, digest);
    }

    // SQLite validates transaction IDs before delivering each row. During
    // writer startup its decision state already folds every custody revision.
    // Keep all order-sensitive history here, then copy custody only once.
    pub(crate) fn sql_startup_row(&mut self, row: &Value) -> Result<()> {
        self.history_row(row)
    }

    pub(crate) fn sql_finish(
        &mut self,
        state: &crate::store::coordination_write::State,
    ) -> Result<()> {
        if !self.subjects.is_empty() || !self.live.is_empty() || !self.handoffs.is_empty() {
            return Err(StoreError::Invalid("Expected an empty custody projection"));
        }
        // State uses IndexMap::insert. Revisions keep the first insertion
        // position, including multiple assignments in one transaction.
        self.latest(
            state.subjects.values(),
            state.liveness.values(),
            state.handoffs.values(),
        );
        Ok(())
    }

    // Standalone replays and post-commit updates do not have the writer's
    // final state. Always fold the complete transaction for those readers.
    pub(in crate::projection) fn fold(&mut self, row: &Value) -> Result<()> {
        self.latest(
            super::rows(&row["subjects"]).iter(),
            super::rows(&row["liveness"]).iter(),
            super::rows(&row["handoffs"]).iter(),
        );
        self.history_row(row)
    }

    fn latest<'a>(
        &mut self,
        subjects: impl Iterator<Item = &'a Value>,
        liveness: impl Iterator<Item = &'a Value>,
        handoffs: impl Iterator<Item = &'a Value>,
    ) {
        for mut s in subjects.cloned() {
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
            retain(
                &mut s["lease"],
                &["controller", "state", "expiresAt", "version"],
            );
            retain(&mut s["resources"], &["sessionId", "worktreePath"]);
            upsert(
                &mut self.subjects,
                &mut self.state.subjects,
                text(&s["subjectId"]).into(),
                s,
            );
        }
        for item in liveness.cloned() {
            upsert(
                &mut self.live,
                &mut self.state.liveness,
                text(&item["controller"]["controllerId"]).into(),
                item,
            );
        }
        for mut item in handoffs.cloned() {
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
    }

    fn history_row(&mut self, row: &Value) -> Result<()> {
        for c in super::rows(&row["checkpoints"]) {
            let sql = if c["state"] == "pending" {
                "INSERT OR IGNORE INTO pending VALUES (?,?)"
            } else {
                "DELETE FROM pending WHERE worker=? AND correlation=?"
            };
            self.db
                .prepare_cached(sql)?
                .execute([text(&c["workerId"]), text(&c["correlationId"])])?;
        }
        for audit in super::rows(&row["audits"]) {
            let body = encode_fields(
                audit,
                &["auditId", "operation", "actor", "subjectId", "occurredAt"],
            )?;
            self.db
                .prepare_cached("INSERT INTO audits VALUES (?)")?
                .execute([body])?;
        }
        for e in super::rows(&row["events"]) {
            // UPSERT preserves the first rowid even when the ordinal changes.
            // TS sorts a Map stably by latest ordinal, then first insertion.
            let page = jsjson::stringify(&compact(e))?;
            // The notification feed (p2-notify) needs these uncompacted fields.
            let feed = encode_fields(e, &FEED_EVENT_FIELDS)?;
            let report = encode_fields(
                e,
                &[
                    "workerId",
                    "eventId",
                    "timestamp",
                    "submissionHash",
                    "controllerLeaseVersion",
                    "state",
                    "resolvedBy",
                    "resolvedAt",
                ],
            )?;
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
                    pinned(e),
                    e["waveId"].as_str(),
                    text(&e["kind"]),
                    text(&e["severity"]),
                    page,
                    report,
                    feed
                ])?;
        }
        Ok(())
    }

    fn visit(
        &self,
        sql: &str,
        start: usize,
        mut visit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        let mut query = self.db.prepare(sql)?;
        let mut rows = query.query([start])?;
        while let Some(row) = rows.next()? {
            let entry = jsjson::document(&row.get::<_, String>(0)?)?;
            visit(&entry)?;
        }
        Ok(())
    }

    pub(crate) fn audits_from(
        &self,
        start: usize,
        visit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        self.visit(
            "SELECT body FROM audits ORDER BY rowid LIMIT -1 OFFSET ?",
            start,
            visit,
        )
    }

    pub fn audits(&self, mut visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
        self.audits_from(0, &mut visit)?;
        self.state.audits.iter().try_for_each(visit)
    }

    pub(crate) fn events_from(
        &self,
        start: usize,
        visit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        self.visit(
            "SELECT activity FROM events ORDER BY ordinal,rowid LIMIT -1 OFFSET ?",
            start,
            visit,
        )
    }

    pub fn events(&self, visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
        self.events_from(0, visit)
    }

    /// TS advances by ordinal after each 50-row page. Ties within a
    /// page follow first insertion (rowid), even after event replacement.
    pub(crate) fn attention(
        &self,
        worker: &str,
        mut cursor: u64,
        last: u64,
        mut visit: impl FnMut(&Value, bool),
    ) -> Result<bool> {
        let mut statement = self.db.prepare_cached(
            "SELECT ordinal,feed FROM events WHERE worker=? AND ordinal>? ORDER BY ordinal,rowid LIMIT 50"
        )?;
        for page in 0..20 {
            if cursor >= last {
                return Ok(false);
            }
            let mut rows = statement.query(params![worker, cursor])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                cursor = row.get(0)?;
                let event = jsjson::document(&row.get::<_, String>(1)?)?;
                visit(&event, page == 0);
                count += 1;
            }
            if count == 0 {
                return Ok(false);
            }
        }
        Ok(cursor < last)
    }

    pub(crate) fn interventions(
        &self,
        workers: &std::collections::HashSet<&str>,
    ) -> Result<Vec<Value>> {
        if workers.is_empty() {
            return Ok(vec![]);
        }
        let slots = std::iter::repeat_n("?", workers.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut query = self.db.prepare(&format!(
            "SELECT feed FROM events WHERE rowid IN (
             SELECT rowid FROM events WHERE worker IN ({slots}) AND active=1
             AND kind IN ('EXCEPTION','DECISION_REQUEST') ORDER BY ordinal,rowid LIMIT 17)
             ORDER BY ordinal,rowid"
        ))?;
        let mut rows = query.query(rusqlite::params_from_iter(workers.iter()))?;
        let mut page = Vec::new();
        while let Some(row) = rows.next()? {
            page.push(jsjson::parse(&row.get::<_, String>(0)?)?);
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests;
