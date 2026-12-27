//! History is canonical. The projections are pointers into that history,
//! never separately writable copies of a decision or receipt.
mod decode;
use crate::{
    jsjson::Document,
    store::{self, Result, StoreError, replay::Log, require, seen_ids::SeenIds, string},
};
use rusqlite::{Connection, Transaction, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;
use uuid::Uuid;

const APP: i64 = 0x4344434a; // CDCJ
const VERSION: i64 = 1;
const VALIDATOR: i64 = 1;

// Keep the DDL immutable per version. A future migration must explicitly
// recognize its predecessor, validate and convert under exclusive ownership.
// Reject even an unexpected trigger or index on a known user_version.
const DDL: &[&str] = &[
    "CREATE TABLE migration(
        version INTEGER PRIMARY KEY CHECK(version=1),
        validator INTEGER NOT NULL,
        generation BLOB NOT NULL CHECK(length(generation)=16),
        imported INTEGER NOT NULL CHECK(imported>=0),
        boundary BLOB NOT NULL CHECK(length(boundary)=32)
    ) STRICT",
    "CREATE TABLE metadata(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        seq INTEGER NOT NULL CHECK(seq>=0),
        chain BLOB NOT NULL CHECK(length(chain)=32),
        max_ordinal INTEGER NOT NULL CHECK(max_ordinal>=0)
    ) STRICT",
    "CREATE TABLE history(
        seq INTEGER PRIMARY KEY CHECK(seq>0),
        id TEXT NOT NULL UNIQUE,
        line BLOB NOT NULL,
        chain BLOB NOT NULL CHECK(length(chain)=32)
    ) STRICT",
    "CREATE TABLE occurrences(
        seq INTEGER NOT NULL REFERENCES history(seq),
        kind TEXT NOT NULL,
        pos INTEGER NOT NULL CHECK(pos>=0),
        id TEXT NOT NULL,
        secondary TEXT NOT NULL,
        PRIMARY KEY(seq,kind,pos)
    ) STRICT, WITHOUT ROWID",
    "CREATE UNIQUE INDEX revisions ON occurrences(kind,id,secondary,seq,pos)",
    "CREATE TABLE heads(
        kind TEXT NOT NULL CHECK(kind!='audits'),
        id TEXT NOT NULL,
        secondary TEXT NOT NULL,
        first_seq INTEGER NOT NULL,
        first_pos INTEGER NOT NULL,
        seq INTEGER NOT NULL,
        pos INTEGER NOT NULL,
        PRIMARY KEY(kind,id,secondary),
        FOREIGN KEY(kind,id,secondary,first_seq,first_pos)
            REFERENCES occurrences(kind,id,secondary,seq,pos),
        FOREIGN KEY(kind,id,secondary,seq,pos)
            REFERENCES occurrences(kind,id,secondary,seq,pos)
    ) STRICT, WITHOUT ROWID",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Tip {
    pub seq: usize,
    chain: [u8; 32],
    max_ordinal: u64,
}

impl Tip {
    pub fn empty(id: Uuid) -> Self {
        let chain = Sha256::new()
            .chain_update(b"cyberdeck-coordination-v1\0")
            .chain_update(id.as_bytes())
            .finalize()
            .into();
        Self {
            seq: 0,
            chain,
            max_ordinal: 0,
        }
    }

    pub fn read(db: &Connection) -> Result<Self> {
        Ok(db
            .prepare_cached("SELECT seq,chain,max_ordinal FROM metadata WHERE singleton=1")?
            .query_row([], |row| {
                Ok(Self {
                    seq: row.get(0)?,
                    chain: row.get(1)?,
                    max_ordinal: row.get(2)?,
                })
            })?)
    }

    pub fn publish(&self, tx: &Transaction<'_>) -> Result<()> {
        require(
            tx.prepare_cached("UPDATE metadata SET seq=?,chain=?,max_ordinal=? WHERE singleton=1")?
                .execute(params![self.seq, self.chain, self.max_ordinal])?
                == 1,
        )
    }

    fn advance(&mut self, row: &Value, raw: &[u8]) {
        self.seq += 1;
        self.chain = Sha256::new()
            .chain_update(self.chain)
            .chain_update((self.seq as u64).to_be_bytes())
            .chain_update(raw)
            .chain_update(b"\n")
            .finalize()
            .into();
        for event in store::list(row, "events") {
            self.max_ordinal = self.max_ordinal.max(store::number(event, "ordinal"));
        }
    }

    pub fn insert(&mut self, tx: &Transaction<'_>, row: &Value, raw: &[u8]) -> Result<()> {
        self.advance(row, raw);
        tx.prepare_cached("INSERT INTO history VALUES(?,?,?,?)")?
            .execute(params![
                self.seq,
                string(row, "transactionId")?,
                raw,
                self.chain
            ])?;
        let mut occurrence = tx.prepare_cached("INSERT INTO occurrences VALUES(?,?,?,?,?)")?;
        let mut head = tx.prepare_cached(
            "INSERT INTO heads VALUES(?1,?2,?3,?4,?5,?4,?5)
             ON CONFLICT(kind,id,secondary) DO UPDATE SET seq=excluded.seq,pos=excluded.pos",
        )?;
        entries(row, |kind, pos, id, secondary| {
            occurrence.execute(params![self.seq, kind, pos, id, secondary])?;
            if kind != "audits" {
                head.execute(params![kind, id, secondary, self.seq, pos])?;
            }
            Ok(())
        })
    }

    pub fn record_import(&self, tx: &Transaction<'_>, id: Uuid) -> Result<()> {
        tx.execute(
            "INSERT INTO migration VALUES(?,?,?,?,?)",
            params![VERSION, VALIDATOR, id.as_bytes(), self.seq, self.chain],
        )?;
        tx.execute(
            "INSERT INTO metadata VALUES(1,?,?,?)",
            params![self.seq, self.chain, self.max_ordinal],
        )?;
        Ok(())
    }
}

// Alphabetical in SQLite BINARY collation to match the ordered occurrence stream.
fn entries(
    row: &Value,
    mut visit: impl FnMut(&str, usize, &str, &str) -> Result<()>,
) -> Result<()> {
    for kind in [
        "audits",
        "checkpoints",
        "events",
        "handoffs",
        "liveness",
        "receipts",
        "subjects",
    ] {
        for (pos, item) in store::list(row, kind).iter().enumerate() {
            let key = |k| string(item, k);
            let (id, secondary) = match kind {
                "audits" => (key("auditId")?, ""),
                "checkpoints" => (key("workerId")?, key("correlationId")?),
                "events" => (key("eventId")?, ""),
                "handoffs" => (key("handoffId")?, ""),
                "liveness" => (string(&item["controller"], "controllerId")?, ""),
                "receipts" => (key("mutationId")?, ""),
                _ => (key("subjectId")?, ""),
            };
            visit(kind, pos, id, secondary)?;
        }
    }
    Ok(())
}

pub(super) fn initialize(tx: &Transaction<'_>) -> Result<()> {
    tx.pragma_update(None, "application_id", APP)?;
    tx.pragma_update(None, "user_version", VERSION)?;
    for ddl in DDL {
        tx.execute(ddl, [])?;
    }
    Ok(())
}

pub(super) fn verify_schema(db: &Connection, id: Uuid) -> Result<()> {
    let app: i64 = db.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if app != APP || version != VERSION {
        return Err(StoreError::Invalid("SCHEMA_VERSION_UNSUPPORTED"));
    }
    let mut stmt =
        db.prepare("SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY rowid")?;
    let mut rows = stmt.query([])?;
    for ddl in DDL {
        let row = rows.next()?.ok_or_else(store::corrupt)?;
        require(row.get::<_, String>(0)? == *ddl)?;
    }
    require(rows.next()?.is_none())?;
    require(
        db.query_row(
            "SELECT count(*) FROM migration WHERE version=? AND validator=? AND generation=?",
            params![VERSION, VALIDATOR, id.as_bytes()],
            |r| r.get::<_, i64>(0),
        )? == 1,
    )
}

pub(super) fn validate(
    db: &Transaction<'_>,
    path: &Path,
    id: Uuid,
    tip: Tip,
    mut visit: impl FnMut(&str, usize, Document) -> Result<()>,
) -> Result<SeenIds> {
    #[cfg(test)]
    let mut phases = phases::Profile::new();
    // Traverse the history table's leaf pages in key order before the
    // integrity checker probes its unique index and follows foreign keys.
    // This checks cardinality early and allows sequential readahead on a
    // cold database, using the same pinned snapshot and SQLite descriptor.
    let rows: usize = db.query_row("SELECT count(*) FROM history NOT INDEXED", [], |r| r.get(0))?;
    require(rows == tip.seq)?;
    #[cfg(test)]
    phases.mark("history_count");
    let status: String = db.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    require(status == "ok")?;
    #[cfg(test)]
    phases.mark("integrity");
    require(
        db.prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_none(),
    )?;
    #[cfg(test)]
    phases.mark("foreign_keys");
    // Each head's exact first and last occurrence must exist (FKs). No
    // revision may lie outside that closed interval or lack its head.
    let invalid: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM occurrences AS o INDEXED BY revisions
            LEFT JOIN heads AS h USING(kind,id,secondary)
            WHERE o.kind!='audits' AND (
                h.kind IS NULL OR (o.seq,o.pos)<(h.first_seq,h.first_pos)
                               OR (o.seq,o.pos)>(h.seq,h.pos)
            )
        )",
        [],
        |r| r.get(0),
    )?;
    require(!invalid)?;
    #[cfg(test)]
    phases.mark("heads");
    let (imported, boundary): (usize, [u8; 32]) = db.query_row(
        "SELECT imported,boundary FROM migration WHERE version=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut current = Tip::empty(id);
    require(imported <= tip.seq && (imported != 0 || current.chain == boundary))?;
    let mut history = db.prepare("SELECT seq,id,line,chain FROM history ORDER BY seq")?;
    let mut occurrences =
        db.prepare("SELECT seq,kind,pos,id,secondary FROM occurrences ORDER BY seq,kind,pos")?;
    let rows = history.query([])?;
    let mut items = occurrences.query([])?;
    let mut seen = SeenIds::default();
    decode::scan(path, rows, tip.seq, |data, row| {
        let n = current.seq + 1;
        require(data.seq == n)?;
        Log::Coordination(path).remember(&row, n, &mut seen)?;
        current.advance(&row, data.line.as_bytes());
        require(
            data.id == string(&row, "transactionId")?
                && data.chain == current.chain
                && (n != imported || current.chain == boundary),
        )?;
        // Bounded memory. Consume one occurrence in lockstep with each
        // decoded entry, including overwritten and duplicate external IDs.
        entries(&row, |kind, pos, key, secondary| {
            let item = items.next()?.ok_or_else(store::corrupt)?;
            require(
                item.get::<_, usize>(0)? == n
                    && item.get_ref(1)?.as_str().map_err(|_| store::corrupt())? == kind
                    && item.get::<_, usize>(2)? == pos
                    && item.get_ref(3)?.as_str().map_err(|_| store::corrupt())? == key
                    && item.get_ref(4)?.as_str().map_err(|_| store::corrupt())? == secondary,
            )
        })?;
        #[cfg(test)]
        phases.mark("history");
        visit(&data.line, n, row)?;
        #[cfg(test)]
        phases.mark("materialize");
        Ok(())
    })?;
    require(current == tip && items.next()?.is_none())?;
    #[cfg(test)]
    phases.finish(tip.seq);
    Ok(seen)
}

#[cfg(test)]
mod phases {
    use std::{collections::BTreeMap, time::Instant};

    // Only for attributing elapsed time in the isolated storage benchmark.
    // A scan is never optional, including scans outside the startup timer.
    pub(super) struct Profile {
        last: Option<Instant>,
        ns: BTreeMap<&'static str, u64>,
    }

    impl Profile {
        pub fn new() -> Self {
            Self {
                last: (std::env::var("CD_BENCH_PHASES").as_deref() == Ok("1")).then(Instant::now),
                ns: BTreeMap::new(),
            }
        }
        pub fn mark(&mut self, phase: &'static str) {
            if let Some(last) = &mut self.last {
                let now = Instant::now();
                *self.ns.entry(phase).or_default() += now.duration_since(*last).as_nanos() as u64;
                *last = now;
            }
        }
        pub fn finish(self, rows: usize) {
            if self.last.is_some() {
                eprintln!(
                    "BROKER_PHASE_NS {}",
                    serde_json::json!({"rows": rows,"ns": self.ns})
                );
            }
        }
    }
}
