//! If no activity directory exists, every frame is generated here from
//! validated coordination records. Build the disposable location index in
//! the same pass instead of serializing, reparsing and validating a second
//! journal. Existing journals always go through R2's proof/retirement checks.
use super::{
    Result, StoreError,
    activity::project,
    history::{History, Scratch},
    millis, text,
};
use crate::jsjson::{self, Js};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use uuid::Uuid;

const SEGMENT: usize = 1 << 20;
const FRAME: usize = 256 << 10;
const CAP: u64 = 2 << 30;

pub(super) struct Backfill {
    db: Connection,
    file: File,
    high_water: u64,
    // Preserve logical TS segment and offset columns (they affect page count)
    // while storing the bytes contiguously in one unlinked temporary file.
    starts: HashMap<u64, u64>,
}

fn blob(id: &str) -> Result<[u8; 16]> {
    Uuid::parse_str(id)
        .map(Uuid::into_bytes)
        .map_err(|_| StoreError::Invalid("Invalid activity identifier"))
}

impl Backfill {
    pub fn build(root: &Path, history: &History, prior: Option<&Self>) -> Result<(Self, Value)> {
        let scratch = Scratch::new(root)?;
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(scratch.0.join("projection"))?;
        drop(scratch);
        let mut output = BufWriter::with_capacity(64 * 1024, &file);
        let db = Connection::open("")?;
        // Same columns and indexes as ActivityDiskIndex, including the
        // retired table. health.indexBytes reports actual SQLite page bytes.
        db.execute_batch("PRAGMA page_size=1024; PRAGMA cache_size=-16384; PRAGMA temp_store=FILE;
            PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
            CREATE TABLE activity(sequence INTEGER PRIMARY KEY, source BLOB UNIQUE NOT NULL, run BLOB NOT NULL,
                segment INTEGER NOT NULL, offset INTEGER NOT NULL, bytes INTEGER NOT NULL, observed REAL NOT NULL,
                session BLOB NOT NULL, proof BLOB, frameHash BLOB NOT NULL);
            CREATE INDEX activity_run ON activity(run, sequence);
            CREATE INDEX activity_session ON activity(session, sequence);
            CREATE TABLE retired(source BLOB PRIMARY KEY, proof BLOB NOT NULL) WITHOUT ROWID;
            BEGIN;")?;
        let mut insert =
            db.prepare("INSERT OR IGNORE INTO activity VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")?;
        let mut starts = HashMap::from([(0, 0)]);
        let (mut segment, mut offset, mut bytes, mut count, mut dropped) =
            (0u64, 0usize, 0u64, 0u64, 0u64);
        let mut gap_bytes = 0u64;
        // Reuse the prior disposable index as the source-to-cursor map.
        // Replaying audits before reports must not move existing reports.
        let mut high_water = prior.map_or(0, |p| p.high_water);
        let mut lookup = prior
            .map(|p| {
                p.db.prepare(
                    "SELECT sequence, CAST(observed AS INTEGER) FROM activity WHERE source=?",
                )
            })
            .transpose()?;
        project(history, |mut event| {
            if event["sessionId"].is_null() {
                // A missing attribution is a single retired gap per source key.
                let key = Sha256::digest(format!(
                    "missing-session:{}",
                    jsjson::node_utf8(text(&event["sourceKey"]))
                ));
                if db.execute(
                    "INSERT OR IGNORE INTO retired VALUES (?, zeroblob(32))",
                    [key.as_slice()],
                )? == 1
                {
                    dropped += 1;
                    gap_bytes += 64;
                }
                return Ok(true);
            }
            let source = Sha256::digest(jsjson::node_utf8(text(&event["sourceKey"])).as_bytes());
            let prior = match &mut lookup {
                Some(q) => q
                    .query_row([source.as_slice()], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?,
                None => None,
            };
            let sequence = if let Some((seq, observed)) = prior {
                event["observedAt"] = super::iso(observed).into();
                seq
            } else {
                high_water + 1
            };
            event["sequence"] = sequence.into();
            let mut line = jsjson::to_vec(&Js(&event))?;
            line.push(b'\n');
            if line.len() > FRAME {
                dropped += 1;
                return Ok(false);
            }
            let observed = millis(&event["observedAt"])
                .ok_or(StoreError::Invalid("Invalid observation time"))?;
            let run = blob(text(&event["runId"]))?;
            let session = blob(text(&event["sessionId"]))?;
            if let Some(fields) = event.as_object_mut() {
                fields.shift_remove("sequence");
                fields.shift_remove("observedAt");
            }
            let proof = Sha256::digest(jsjson::to_vec(&(2, Js(&event)))?);
            let rotate = offset > 0 && offset + line.len() > SEGMENT;
            let n = insert.execute(params![
                sequence,
                source.as_slice(),
                run.as_slice(),
                if rotate { sequence } else { segment },
                if rotate { 0 } else { offset },
                line.len(),
                observed,
                session.as_slice(),
                proof.as_slice(),
                Sha256::digest(&line).as_slice()
            ])?;
            if n == 0 {
                let prior: Vec<u8> = db.query_row(
                    "SELECT proof FROM activity WHERE source=?",
                    [source.as_slice()],
                    |r| r.get(0),
                )?;
                if prior != proof.as_slice() {
                    dropped += 1;
                    return Ok(false);
                }
                return Ok(true);
            }
            if rotate {
                segment = sequence;
                starts.insert(segment, bytes);
                offset = 0
            }
            output.write_all(&line)?;
            high_water = high_water.max(sequence);
            count += 1;
            offset += line.len();
            bytes += line.len() as u64;
            Ok(true)
        })?;
        drop(insert);
        output.flush()?;
        drop(output);
        db.execute_batch("COMMIT; PRAGMA cache_size=-2048; PRAGMA shrink_memory;")?;
        let pages = db.query_row("PRAGMA page_count", [], |row| row.get::<_, u64>(0))?;
        let health = json!({"degraded":dropped>0,"dropped":dropped,"retained":count,
            "journalBytes":bytes+gap_bytes,"indexBytes":pages*1024,"capBytes":CAP,
            "pinned":0,"uncertain":false,"pendingGap":false});
        Ok((
            Self {
                db,
                file,
                starts,
                high_water,
            },
            health,
        ))
    }

    fn frame(&self, row: &rusqlite::Row<'_>) -> Result<Value> {
        let start = self
            .starts
            .get(&row.get::<_, u64>(0)?)
            .ok_or(StoreError::Invalid("ACTIVITY_INDEX_CONFLICT"))?;
        let mut line = vec![0; row.get::<_, usize>(2)?];
        self.file
            .read_exact_at(&mut line, start + row.get::<_, u64>(1)?)?;
        let hash: Vec<u8> = row.get(3)?;
        if hash != Sha256::digest(&line).as_slice() {
            return Err(StoreError::Invalid("ACTIVITY_JOURNAL_CHANGED"));
        }
        Ok(jsjson::parse_slice(&line)?)
    }

    // When the durable directory first appears, the overlay inherits the
    // published cursor order, which can differ from physical replay order.
    pub fn visit(&self, mut capture: impl FnMut(Value) -> Result<bool>) -> Result<()> {
        let mut query = self
            .db
            .prepare("SELECT segment, offset, bytes, frameHash FROM activity ORDER BY sequence")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            capture(self.frame(row)?)?;
        }
        Ok(())
    }

    pub fn read(&self, id: &str, session: bool, after: u64, limit: usize) -> Result<Vec<Value>> {
        let sql = if session {
            "SELECT segment, offset, bytes, frameHash FROM activity WHERE session=? AND sequence>? ORDER BY sequence LIMIT ?"
        } else {
            "SELECT segment, offset, bytes, frameHash FROM activity WHERE run=? AND sequence>? ORDER BY sequence LIMIT ?"
        };
        let mut query = self.db.prepare_cached(sql)?;
        let mut rows = query.query(params![blob(id)?.as_slice(), after, limit])?;
        let mut page = vec![];
        while let Some(row) = rows.next()? {
            page.push(self.frame(row)?);
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::AgentActivityStore;
    use std::fs;

    #[test]
    fn backfilled_frames_match_r2_page_and_attribution_proofs() {
        let root = tempfile::tempdir().unwrap();
        let seed = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/store/ts");
        let history = History::open(&seed).unwrap();
        let (index, health) = Backfill::build(root.path(), &history, None).unwrap();
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
        let id = "00000000-0000-4000-8000-000000000001";
        let mut bytes = vec![0; health["journalBytes"].as_u64().unwrap() as usize];
        index.file.read_exact_at(&mut bytes, 0).unwrap();
        fs::write(root.path().join("activity.jsonl"), bytes).unwrap();
        let mut r2 = AgentActivityStore::open(root.path()).unwrap();
        assert_eq!(health, r2.health().unwrap());
        let page = index.read(id, false, 0, 100).unwrap();
        assert!(!page.is_empty());
        assert_eq!(page, r2.read(id, 0, 100).unwrap());
        for event in page {
            assert_eq!(r2.source_status(&event).unwrap(), Some("retained"));
        }
        assert_eq!(
            index.read(id, true, 2, 3).unwrap(),
            r2.read_session(id, 2, 3).unwrap()
        );
    }
}
