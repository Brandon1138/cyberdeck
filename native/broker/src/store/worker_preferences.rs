//! Box-wide defaults. Manual composer launches do not consult this log.
use super::{Result, StoreError, bindings::node, files, lines::visit_committed, wire};
use crate::jsjson;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub struct WorkerPreferenceStore {
    pub path: PathBuf,
}

impl WorkerPreferenceStore {
    pub fn new(state: &Path) -> Self {
        Self {
            path: state.join("preferences/workers.jsonl"),
        }
    }

    pub fn get(&self) -> Result<bool> {
        let mut current = false;
        let file = files::optional(std::fs::File::open(&self.path))
            .map_err(|e| node::open(e.into(), &self.path))?;
        visit_committed(file.as_ref(), |line, n| {
            if wire::trim(line).is_empty() {
                return Ok(());
            }
            current = jsjson::document(line)
                .ok()
                .and_then(|row| preference(&row))
                .ok_or_else(|| {
                    StoreError::diagnostic(
                        "INTERNAL_ERROR",
                        format!("Invalid worker preference at line {n}"),
                        Some(n),
                    )
                })?;
            Ok(())
        })
        .map_err(|e| node::failure(e, "read", None))?;
        Ok(current)
    }

    pub fn set(&mut self, caveman: bool, event_id: &str, at: &str) -> Result<()> {
        let row = json!({"recordType":"worker.preferences","eventId":event_id,
            "persistedAt":at,"preferences":{"caveman":caveman}});
        super::require(preference(&row).is_some())?;
        // As in TS, an incomplete suffix is ignored on read and never repaired on append.
        use std::io::Write;
        let bytes = wire::line(&row)?;
        let mut file =
            files::open_private_append_file(&self.path).map_err(|e| node::open(e, &self.path))?;
        file.write_all(&bytes)
            .map_err(|e| node::failure(e.into(), "write", None))?;
        file.sync_all()
            .map_err(|e| node::failure(e.into(), "fsync", None))?;
        files::close(file).map_err(|e| node::failure(e, "close", None))
    }
}

fn preference(row: &Value) -> Option<bool> {
    let at = row["persistedAt"].as_str()?;
    if row["recordType"] != "worker.preferences"
        || !super::orchestrator_grants::uuid(row["eventId"].as_str()?)
        || at.as_bytes().get(10) != Some(&b'T')
        || !at.ends_with('Z')
        || at.as_bytes().get(17)? >= &b'6'
        || OffsetDateTime::parse(at, &Rfc3339).is_err()
    {
        return None;
    }
    match row["preferences"].as_object()?.get("caveman") {
        None => Some(false),
        Some(value) => value.as_bool(),
    }
}
