//! Write projection. Audits are historical evidence, not inputs to a decision.
//! Receipts (including pre-handoff records) are needed for idempotent retries.
mod events;
mod journal;
mod packed;
mod publication;
pub(crate) mod sqlite;
pub(crate) use super::wire::zod_len;
pub(crate) use events::{History, pinned};
pub(crate) use journal::{Error, Journal, Writer};
pub(crate) use publication::Publication;

use crate::jsjson::Document;
use indexmap::IndexMap;
use serde_json::Value;
use std::collections::HashMap;

// Deferred private projections use the same wire validator as disk replay.
pub(crate) fn parse_committed(raw: &str) -> super::Result<Document> {
    super::replay::Log::Coordination(std::path::Path::new("")).parse_record(raw, 1)
}

#[derive(Default)]
pub(crate) struct State {
    pub subjects: IndexMap<String, Value>,
    workers: HashMap<String, events::WorkerEvents>,
    pub events: packed::Events,
    pub checkpoints: IndexMap<String, Value>,
    pub liveness: IndexMap<String, Value>,
    pub handoffs: IndexMap<String, Value>,
    // Keep the compact JS bytes already counted for checkpoint eligibility.
    // Unknown receipt.result trees may be very deep and rarely get revisited.
    pub receipts: HashMap<String, Box<str>>,
    pub max_ordinal: u64,
}

impl State {
    pub(crate) fn apply(&mut self, row: Value) -> super::Result<u64> {
        let mut row = Document(row);
        let mut retained = 0;
        for field in [
            "subjects",
            "events",
            "checkpoints",
            "liveness",
            "handoffs",
            "receipts",
        ] {
            let Value::Array(entries) = row[field].take() else {
                return Err(super::corrupt());
            };
            for entry in entries {
                let key = |k| super::string(&entry, k).map(str::to_owned);
                let (map, id) = match field {
                    "subjects" => (&mut self.subjects, key("subjectId")?),
                    "events" => {
                        let id = self.record_event(&entry)?;
                        self.events.insert(id, &entry)?;
                        continue;
                    }
                    "checkpoints" => (
                        &mut self.checkpoints,
                        format!("{}\0{}", key("workerId")?, key("correlationId")?),
                    ),
                    "liveness" => (
                        &mut self.liveness,
                        super::string(&entry["controller"], "controllerId")?.to_owned(),
                    ),
                    "handoffs" => (&mut self.handoffs, key("handoffId")?),
                    _ => {
                        let id = key("mutationId")?;
                        let bytes = super::wire::stringify(&Document(entry))?;
                        retained += bytes.len() as u64;
                        self.receipts.insert(id, bytes.into_boxed_str());
                        continue;
                    }
                };
                map.insert(id, entry);
            }
        }
        Ok(retained)
    }
}

pub(crate) fn trim(value: &str) -> &str {
    super::wire::trim(value)
}

#[cfg(test)]
mod benchmark;
