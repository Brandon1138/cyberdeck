//! Exact, case-sensitive membership for replay-only IDs. Payload eviction
//! must never make a duplicate legal. Bound the scratch set independently
//! of the number of historical transactions or superseded notifications.
use super::Result;
use rusqlite::Connection;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct SeenIds {
    memory: HashSet<String>,
    bytes: usize,
    spill: Option<Connection>,
}
impl SeenIds {
    pub fn insert(&mut self, id: &str) -> Result<bool> {
        if self.spill.is_none() {
            if self.memory.len() < 4096 && self.bytes + id.len() <= 256 * 1024 {
                if self.memory.insert(id.to_owned()) {
                    self.bytes += id.len();
                    return Ok(true);
                }
                return Ok(false);
            }
            // Empty filename is an SQLite private temporary file. No
            // rollback or durability is needed for disposable replay data.
            let db = Connection::open("")?;
            db.execute_batch(
                "PRAGMA cache_size=-512; PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
                CREATE TABLE seen(id TEXT PRIMARY KEY) WITHOUT ROWID; BEGIN",
            )?;
            {
                let mut stmt = db.prepare("INSERT INTO seen VALUES (?)")?;
                for prior in &self.memory {
                    stmt.execute([prior])?;
                }
            }
            self.memory = HashSet::new();
            self.spill = Some(db);
        }
        let db = self.spill.as_ref().ok_or_else(super::corrupt)?;
        Ok(db
            .prepare_cached("INSERT OR IGNORE INTO seen VALUES (?)")?
            .execute([id])?
            == 1)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn exact_even_after_spill() -> super::Result<()> {
        let mut ids = super::SeenIds::default();
        for n in 0..10_000 {
            assert!(ids.insert(&n.to_string())?);
        }
        assert!(ids.memory.is_empty());
        for n in [0, 4095, 4096, 9999] {
            assert!(!ids.insert(&n.to_string())?);
        }
        assert!(ids.insert("Case")?);
        assert!(ids.insert("case")?);
        Ok(())
    }
}
