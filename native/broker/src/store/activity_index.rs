//! Same disposable SQLite schema as activity-disk-index.ts. An empty
//! filename gives each reader a private, file-backed temporary database.
//! Only a writable owner holding the broker lock rebuilds the named index.
use super::{Result, StoreError, number, string, wire};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(super) struct Location {
    pub sequence: u64,
    pub segment: u64,
    pub offset: u64,
    pub bytes: usize,
    pub hash: Vec<u8>,
}
pub(super) struct ActivityDiskIndex(Connection);
fn blob(id: &str) -> Vec<u8> {
    // Buffer.from(hex) decodes through the first invalid pair.
    let bytes = id.replace('-', "");
    bytes
        .as_bytes()
        .chunks_exact(2)
        .map_while(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}
fn attribution(event: &Value) -> Result<Vec<u8>> {
    let mut fields = event.clone();
    if let Some(obj) = fields.as_object_mut() {
        obj.shift_remove("sequence");
        obj.shift_remove("observedAt");
    }
    Ok(Sha256::digest(wire::stringify(&json!([2, fields]))?).to_vec())
}

impl ActivityDiskIndex {
    pub fn new(directory: Option<&std::path::Path>) -> Result<Self> {
        let db = if let Some(dir) = directory {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                super::files::optional(std::fs::remove_file(
                    dir.join(format!("activity-index.sqlite{suffix}")),
                ))?;
            }
            let path = dir.join("activity-index.sqlite");
            // TS `new DatabaseSync(path)` leaves SQLite's umask-derived mode.
            Connection::open(&path)?
        } else {
            Connection::open("")?
        };
        // The startup rebuild inserts random-key rows into a ~60 MB file. A 2 MiB
        // cache spills pages on almost every insert, so a named index builds with
        // 32 MiB and drops back to TS's 2 MiB (releasing it) at commit.
        let cache = if directory.is_some() { -32768 } else { -2048 };
        db.execute_batch(&format!("PRAGMA cache_size={cache};"))?;
        db.execute_batch("PRAGMA page_size=1024; PRAGMA temp_store=FILE;
          PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF;
          CREATE TABLE activity(sequence INTEGER PRIMARY KEY, source BLOB UNIQUE NOT NULL, run BLOB NOT NULL,
            segment INTEGER NOT NULL, offset INTEGER NOT NULL, bytes INTEGER NOT NULL, observed REAL NOT NULL,
            session BLOB NOT NULL, proof BLOB, frameHash BLOB NOT NULL);
          CREATE INDEX activity_run ON activity(run, sequence);
          CREATE INDEX activity_session ON activity(session, sequence);
          CREATE TABLE retired(source BLOB PRIMARY KEY, proof BLOB NOT NULL) WITHOUT ROWID;
          BEGIN;")?;
        Ok(Self(db))
    }
    // Include freelist pages even after retirement. Read the size before
    // COMMIT so a failed probe can still roll back the transaction.
    pub fn commit(&self) -> Result<u64> {
        let bytes = self.bytes()?;
        self.0.execute_batch("COMMIT")?;
        Ok(bytes)
    }
    /// Commit the open-time rebuild and return to the steady-state cache.
    pub fn commit_rebuild(&self) -> Result<()> {
        Ok(self
            .0
            .execute_batch("COMMIT; PRAGMA cache_size=-2048; PRAGMA shrink_memory;")?)
    }
    pub fn bytes(&self) -> Result<u64> {
        Ok(self
            .0
            .query_row("PRAGMA page_count", [], |r| r.get::<_, u64>(0))?
            * 1024)
    }
    #[cfg(test)]
    pub fn count(&self) -> Result<u64> {
        Ok(self
            .0
            .query_row("SELECT count(*) FROM activity", [], |r| r.get(0))?)
    }
    pub fn remember(&self, record: &[u8]) -> Result<()> {
        self.0
            .prepare_cached("INSERT INTO retired VALUES (?, ?)")?
            .execute(params![&record[..32], &record[32..]])?;
        Ok(())
    }
    pub fn add(
        &self,
        event: &Value,
        segment: u64,
        offset: u64,
        line: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let key = string(event, "sourceKey")?;
        let source = Sha256::digest(crate::jsjson::node_utf8(key).as_bytes());
        let proof = if key.starts_with("coordination:") {
            if self
                .0
                .prepare_cached("SELECT 1 FROM retired WHERE source=?")?
                .exists([source.as_slice()])?
            {
                return Err(StoreError::Invalid("ACTIVITY_JOURNAL_CONFLICT"));
            }
            Some(attribution(event)?)
        } else {
            None
        };
        let observed = wire::millis(string(event, "observedAt")?).ok_or_else(super::corrupt)?;
        self.0
            .prepare_cached("INSERT INTO activity VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")?
            .execute(params![
                number(event, "sequence"),
                source.as_slice(),
                blob(string(event, "runId")?),
                segment,
                offset,
                line.len(),
                observed,
                blob(string(event, "sessionId")?),
                proof,
                Sha256::digest(line).as_slice()
            ])?;
        Ok(proof.map(|p| [source.as_slice(), &p].concat()))
    }
    pub fn source(&self, input: &Value) -> Result<Option<&'static str>> {
        let key = string(input, "sourceKey")?;
        let source = Sha256::digest(crate::jsjson::node_utf8(key).as_bytes());
        let select = |sql| -> Result<Option<Option<Vec<u8>>>> {
            Ok(self
                .0
                .query_row(sql, [source.as_slice()], |r| r.get(0))
                .optional()?)
        };
        let found = select("SELECT proof FROM activity WHERE source=?")?;
        if !key.starts_with("coordination:") {
            return Ok(found.map(|_| "retained"));
        }
        let (proof, status) = match found {
            Some(p) => (p, "retained"),
            None => (
                select("SELECT proof FROM retired WHERE source=?")?.flatten(),
                "retired",
            ),
        };
        let Some(proof) = proof else { return Ok(None) };
        let mut row = input.clone();
        row["sequence"] = 1.into();
        if proof != attribution(&super::activity::parse_event(&row)?)? {
            return Err(StoreError::Invalid("ACTIVITY_ATTRIBUTION_CONFLICT"));
        }
        Ok(Some(status))
    }
    pub fn page(&self, session: bool, id: &str, after: u64, limit: usize) -> Result<Vec<Location>> {
        let query = if session {
            "SELECT * FROM activity WHERE session=? AND sequence>? ORDER BY sequence LIMIT ?"
        } else {
            "SELECT * FROM activity WHERE run=? AND sequence>? ORDER BY sequence LIMIT ?"
        };
        let mut stmt = self.0.prepare_cached(query)?;
        Ok(stmt
            .query_map(params![blob(id), after, limit], |row| {
                Ok(Location {
                    sequence: row.get(0)?,
                    segment: row.get(3)?,
                    offset: row.get(4)?,
                    bytes: row.get(5)?,
                    hash: row.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}

impl ActivityDiskIndex {
    pub fn begin(&self) -> Result<()> {
        Ok(self.0.execute_batch("BEGIN")?)
    }
    pub fn rollback(&self) {
        let _ = self.0.execute_batch("ROLLBACK");
    }
    pub fn has_gap(&self, source: &[u8]) -> Result<bool> {
        Ok(self
            .0
            .prepare_cached("SELECT 1 FROM retired WHERE source=?")?
            .exists([source])?)
    }
    pub fn prepare_retirement(&self, through: u64) -> Result<()> {
        self.0.execute(
            "INSERT INTO retired SELECT source,proof FROM activity WHERE sequence<=? AND proof IS NOT NULL",
            [through]
        )?;
        Ok(())
    }
    pub fn remove(&self, through: u64) -> Result<()> {
        self.0
            .execute("DELETE FROM activity WHERE sequence<=?", [through])?;
        Ok(())
    }
    pub fn proofs(&self, through: u64, mut write: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let mut stmt=self.0.prepare(
            "SELECT source,proof FROM activity WHERE sequence<=? AND proof IS NOT NULL ORDER BY sequence"
        )?;
        let mut cursor = stmt.query([through])?;
        let mut batch = Vec::with_capacity(64_000);
        while let Some(row) = cursor.next()? {
            for col in [0, 1] {
                batch.extend_from_slice(row.get_ref(col)?.as_blob().map_err(|_| super::corrupt())?);
            }
            if batch.len() == 64_000 {
                write(&batch)?;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            write(&batch)?;
        }
        Ok(())
    }
    pub fn oldest(
        &self,
        mut visit: impl FnMut(u64, i64, &str, bool) -> Result<bool>,
    ) -> Result<()> {
        let mut stmt = self.0.prepare_cached(
            "SELECT sequence,observed,run,proof IS NOT NULL FROM activity ORDER BY sequence",
        )?;
        let mut cursor = stmt.query([])?;
        while let Some(row) = cursor.next()? {
            let bytes = row.get::<_, Vec<u8>>(2)?;
            let id = uuid::Uuid::from_slice(&bytes)
                .map_err(|_| super::corrupt())?
                .to_string();
            if !visit(row.get(0)?, row.get::<_, f64>(1)? as i64, &id, row.get(3)?)? {
                break;
            }
        }
        Ok(())
    }
}
