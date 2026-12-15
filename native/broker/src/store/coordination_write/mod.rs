//! Write projection. Audits are historical evidence, not inputs to a decision.
//! Receipts (including pre-handoff records) are needed for idempotent retries.
mod journal;
pub(crate) use journal::{Error, Journal, Writer};

use crate::jsjson::Document;
use indexmap::{IndexMap, IndexSet};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct State {
    pub subjects: IndexMap<String, Value>,
    pub event_ids: HashMap<String, IndexSet<String>>,
    pub events: IndexMap<String, Value>,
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
                        self.max_ordinal = self.max_ordinal.max(super::number(&entry, "ordinal"));
                        let event_id = key("eventId")?;
                        let worker = key("workerId")?;
                        if let Some(old) = self.events.get(&event_id)
                            && old["workerId"] != worker
                            && let Some(ids) =
                                self.event_ids.get_mut(super::string(old, "workerId")?)
                        {
                            ids.shift_remove(&event_id);
                        }
                        self.event_ids
                            .entry(worker)
                            .or_default()
                            .insert(event_id.clone());
                        (&mut self.events, event_id)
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
