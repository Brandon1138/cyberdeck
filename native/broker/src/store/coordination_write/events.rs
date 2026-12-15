//! WorkerEventIndex for mutation decisions. Positions in State.events are
//! stable: replacement keeps the first insertion and never removes a slot.
use super::State;
use crate::{
    jsjson,
    store::{self, number, string},
};
use serde_json::Value;
use std::{
    cmp::Reverse,
    collections::{BTreeSet, BinaryHeap},
};

const RATE_LIMIT: usize = 20;

#[derive(Default)]
pub(super) struct WorkerEvents {
    max_sequence: u64,
    received: BinaryHeap<Reverse<i64>>,
    unresolved: usize,
    progress: BTreeSet<(Reverse<u64>, usize)>,
    evictable: BTreeSet<(u64, usize)>,
}

#[derive(Default)]
pub(crate) struct History {
    pub max_sequence: u64,
    pub rate_floor: Option<i64>,
    pub active: usize,
    pub progress: Option<Value>,
    pub evictable: Option<Value>,
}

pub(crate) fn pinned(e: &Value) -> bool {
    e["kind"] == "EXCEPTION" || e["kind"] == "DECISION_REQUEST" || e["interventionRequired"] == true
}

impl WorkerEvents {
    fn include(&mut self, e: &Value) {
        self.max_sequence = self.max_sequence.max(number(e, "sequence"));
        if let Some(time) = e["receivedAt"].as_str().and_then(jsjson::date_parse_ms) {
            self.received.push(Reverse(time));
            if self.received.len() > RATE_LIMIT {
                self.received.pop();
            }
        }
    }

    fn active(&mut self, e: &Value, position: usize, add: bool) {
        if e["state"] != "active" {
            return;
        }
        if e["kind"] == "PROGRESS" {
            let key = (Reverse(number(e, "sequence")), position);
            if add {
                self.progress.insert(key);
            } else {
                self.progress.remove(&key);
            }
        }
        if pinned(e) {
            if add {
                self.unresolved += 1;
            } else {
                self.unresolved -= 1;
            }
        } else {
            let key = (number(e, "ordinal"), position);
            if add {
                self.evictable.insert(key);
            } else {
                self.evictable.remove(&key);
            }
        }
    }
}

impl State {
    pub(super) fn record_event(&mut self, e: &Value) -> store::Result<String> {
        let id = string(e, "eventId")?;
        let worker = string(e, "workerId")?;
        let mut new_submission = true;
        let mut position = self.events.len();
        if let Some((index, _, old)) = self.events.get_full(id) {
            position = index;
            let prior = string(old, "workerId")?;
            let history = self.workers.get_mut(prior).ok_or_else(store::corrupt)?;
            history.active(old, index, false);
            new_submission = worker != prior
                || e["sequence"] != old["sequence"]
                || e["receivedAt"] != old["receivedAt"];
            // Only a replaced submission identity during replay can lower
            // sequence or remove a rate sample. Ordinary moves never rescan.
            if new_submission {
                history.max_sequence = 0;
                history.received.clear();
                for (other, event) in &self.events {
                    if other != id && event["workerId"] == prior {
                        history.include(event);
                    }
                }
            }
        }
        let history = self.workers.entry(worker.into()).or_default();
        if new_submission {
            history.include(e);
        }
        history.active(e, position, true);
        self.max_ordinal = self.max_ordinal.max(number(e, "ordinal"));
        Ok(id.into())
    }

    pub(crate) fn unresolved(&self, worker: &str) -> usize {
        self.workers.get(worker).map_or(0, |h| h.unresolved)
    }

    pub(crate) fn history(&self, worker: &str) -> History {
        let Some(h) = self.workers.get(worker) else {
            return History::default();
        };
        History {
            max_sequence: h.max_sequence,
            rate_floor: h
                .received
                .peek()
                .filter(|_| h.received.len() == RATE_LIMIT)
                .map(|t| t.0),
            active: h.unresolved + h.evictable.len(),
            progress: h.progress.first().map(|&(_, i)| self.events[i].clone()),
            evictable: h.evictable.first().map(|&(_, i)| self.events[i].clone()),
        }
    }
}
