use super::{FullReplay, Result, StoreError, ValidatedJournal, require, string, wire};
use indexmap::IndexMap;
use serde_json::Value;
use std::path::Path;

#[derive(Default)]
pub struct Catalog {
    latest: IndexMap<String, Entry>,
}
struct Entry {
    record: Value,
    hashes: [Option<String>; 2],
}

impl Catalog {
    fn apply(&mut self, raw: crate::jsjson::Document) -> Result<()> {
        if raw["recordType"] == "session.deleted" {
            let deletion = wire::parse("deletion", &raw)?;
            self.latest.shift_remove(string(&deletion, "sessionId")?);
            return Ok(());
        }
        let v2 = raw["schemaVersion"].as_f64() == Some(2.0);
        let mut record = if v2 {
            wire::parse("snapshot", &raw)?["snapshot"].take()
        } else {
            wire::parse("legacy", &raw)?["record"].take()
        };
        let id = string(&record, "id")?.to_owned();
        let mut hashes = [None, None];
        // Move only referenced fields. An omitted field clears both the
        // value and its digest, including across delete/reinsert.
        for (i, key) in ["providerInstructions", "launchRecord"]
            .iter()
            .copied()
            .enumerate()
        {
            if let Some(expected) = record[key]["sha256"].as_str() {
                let old = self.latest.get_mut(&id).ok_or_else(super::corrupt)?;
                require(old.record.get(key).is_some())?;
                let hash = match old.hashes[i].take() {
                    Some(hash) => hash,
                    None => wire::digest(wire::stringify(&old.record[key])?),
                };
                require(hash == expected)?;
                record[key] = old.record[key].take();
                hashes[i] = Some(hash);
            }
        }
        self.latest.insert(id, Entry { record, hashes });
        Ok(())
    }
}
fn catalog(file: Option<&std::fs::File>) -> Result<Catalog> {
    let mut state = Catalog::default();
    super::lines::visit_committed(file, |line, number| {
        if wire::trim(line).is_empty() {
            return Ok(());
        }
        crate::jsjson::document(line)
            .map_err(StoreError::from)
            .and_then(|row| state.apply(row))
            .map_err(|_| StoreError::Record {
                code: "Invalid session catalog record",
                line: number,
            })
    })?;
    Ok(state)
}

pub struct SessionStore(ValidatedJournal<FullReplay<Catalog>>);
impl SessionStore {
    pub fn new(state: &Path) -> Self {
        Self(ValidatedJournal::new(
            state.join("sessions/catalog.jsonl"),
            FullReplay(catalog),
        ))
    }
    pub fn load(&mut self) -> Result<Vec<Value>> {
        let before = super::lines::version(self.0.path())?;
        let rows = self
            .0
            .read_selected(|c| c.latest.values().map(|e| e.record.clone()).collect())?;
        if super::lines::version(self.0.path())? != before {
            return Err(StoreError::Changed("Session catalog changed"));
        }
        Ok(rows)
    }
}
