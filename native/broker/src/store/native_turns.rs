//! Bound the memory used by a preview scan of a large, previously unseen
//! native history. Keep pending turns in source order, first occurrence
//! wins. Only materialize the complete result on an explicit turn read.
use super::{Result, string};
use indexmap::IndexMap;
use rusqlite::{Connection, params};
use serde_json::Value;

#[derive(Default)]
pub(super) struct PendingTurns {
    memory: IndexMap<String, Value>,
    bytes: usize,
    spill: Option<Connection>,
}

fn persist(db: &Connection, turn: &Value) -> Result<()> {
    db.prepare_cached("INSERT OR IGNORE INTO pending VALUES (?,?,?)")?
        .execute(params![
            string(turn, "id")?,
            string(turn, "occurredAt")?,
            crate::jsjson::stringify(turn)?
        ])?;
    Ok(())
}

impl PendingTurns {
    pub fn push(&mut self, turn: Value) -> Result<()> {
        let id = string(&turn, "id")?;
        if self.spill.is_none() {
            if self.memory.contains_key(id) {
                return Ok(());
            }
            let bytes =
                id.len() + string(&turn, "text")?.len() + string(&turn, "occurredAt")?.len();
            if self.memory.len() < 1024 && self.bytes + bytes <= 512 * 1024 {
                self.bytes += bytes;
                self.memory.insert(id.to_owned(), turn);
                return Ok(());
            }
            let db = Connection::open("")?;
            db.execute_batch(
                "PRAGMA cache_size=-512; PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
                CREATE TABLE pending(id TEXT UNIQUE, at TEXT, body TEXT); BEGIN;",
            )?;
            for row in self.memory.values() {
                persist(&db, row)?;
            }
            self.memory = IndexMap::new();
            self.spill = Some(db);
        }
        persist(self.spill.as_ref().ok_or_else(super::corrupt)?, &turn)
    }

    pub fn retain(&mut self, unseen: impl Fn(&str, &str) -> bool) -> Result<()> {
        let Some(db) = &self.spill else {
            self.bytes = 0;
            self.memory.retain(|id, turn| {
                let at = turn["occurredAt"].as_str().unwrap_or_default();
                if !unseen(id, at) {
                    return false;
                }
                self.bytes += id.len() + at.len() + turn["text"].as_str().map_or(0, str::len);
                true
            });
            return Ok(());
        };
        let mut scan = db.prepare_cached(
            "SELECT rowid, id, at FROM pending WHERE rowid > ? ORDER BY rowid LIMIT 256",
        )?;
        let mut remove = db.prepare_cached("DELETE FROM pending WHERE rowid = ?")?;
        let mut last = 0_i64;
        loop {
            let previous = last;
            let mut expired = Vec::new();
            {
                let mut rows = scan.query([last])?;
                while let Some(row) = rows.next()? {
                    last = row.get(0)?;
                    if !unseen(&row.get::<_, String>(1)?, &row.get::<_, String>(2)?) {
                        expired.push(last);
                    }
                }
            }
            if previous == last {
                return Ok(());
            }
            for rowid in expired {
                remove.execute([rowid])?;
            }
        }
    }

    pub fn collect(&self) -> Result<Vec<Value>> {
        let Some(db) = &self.spill else {
            return Ok(self.memory.values().cloned().collect());
        };
        let mut scan = db.prepare_cached("SELECT body FROM pending ORDER BY rowid")?;
        let mut rows = scan.query([])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            result.push(crate::jsjson::parse(&row.get::<_, String>(0)?)?);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn spill_preserves_order_identity_and_retention() -> Result<()> {
        let mut turns = PendingTurns::default();
        for n in 0..1100 {
            turns.push(json!({"id":n.to_string(),"text":"hello","occurredAt":"one"}))?;
        }
        turns.push(json!({"id":"1000","text":"late","occurredAt":"two"}))?;
        turns.retain(|id, _| id.len() > 3)?;
        let all = turns.collect()?;
        assert_eq!(all.len(), 100);
        assert_eq!(all[0]["text"], "hello");
        assert_eq!(all[0]["id"], "1000");
        assert_eq!(all[99]["id"], "1099");
        Ok(())
    }
}
