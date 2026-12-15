//! WorkerEventIndex selects only the last version of each event. Receipt and
//! sequence checks include inactive events, queue capacity does not.
use super::*;
use indexmap::IndexSet;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

const RATE_LIMIT: usize = 20;
const WINDOW_MS: i64 = 60_000;
const QUEUE_LIMIT: usize = 256;

pub(super) fn pinned(event: &Value) -> bool {
    event["kind"] == "EXCEPTION"
        || event["kind"] == "DECISION_REQUEST"
        || event["interventionRequired"] == true
}

#[derive(Default)]
pub(super) struct History {
    pub max_sequence: u64,
    received: BinaryHeap<Reverse<i64>>,
    active: usize,
    progress: Option<Value>,
    evictable: Option<Value>,
}

impl History {
    pub fn scan<'a>(events: impl Iterator<Item = &'a Value>, worker: &str) -> Self {
        let mut history = Self::default();
        let mut progress: Option<&Value> = None;
        let mut evictable: Option<&Value> = None;
        for event in events.filter(|e| e["workerId"] == worker) {
            let sequence = num(&event["sequence"]);
            history.max_sequence = history.max_sequence.max(sequence);
            if let Some(time) = jsjson::date_parse_ms(text(&event["receivedAt"])) {
                history.received.push(Reverse(time));
                if history.received.len() > RATE_LIMIT {
                    history.received.pop();
                }
            }
            if event["state"] != "active" {
                continue;
            }
            history.active += 1;
            if event["kind"] == "PROGRESS"
                && progress.is_none_or(|p| sequence > num(&p["sequence"]))
            {
                progress = Some(event);
            }
            if !pinned(event)
                && evictable.is_none_or(|e| num(&event["ordinal"]) < num(&e["ordinal"]))
            {
                evictable = Some(event);
            }
        }
        history.progress = progress.cloned();
        history.evictable = evictable.cloned();
        history
    }

    pub fn rate_limited(&self, now: &str) -> bool {
        self.received.len() == RATE_LIMIT
            && self.received.peek().is_some_and(|earliest| {
                jsjson::date_parse_ms(now).is_some_and(|at| earliest.0 > at - WINDOW_MS)
            })
    }

    /// The caller reserves ordinals before checkpoint validation, exactly as TS.
    pub fn enqueue(
        self,
        event: &Value,
        submission_hash: String,
        now: &str,
        mut ordinal: impl FnMut() -> u64,
    ) -> Option<(Vec<Value>, Value)> {
        let mut changed = Vec::new();
        let mut ack =
            json!({"code":"accepted","eventId":event["eventId"],"sequence":event["sequence"]});
        let mut stored = event.clone();
        if event["kind"] == "PROGRESS"
            && let Some(mut previous) = self.progress
        {
            merge(&previous, &mut stored);
            previous["ordinal"] = ordinal().into();
            previous["state"] = "superseded".into();
            previous["supersededBy"] = event["eventId"].clone();
            previous["resolvedAt"] = now.into();
            ack["supersededEventIds"] = json!([previous["eventId"]]);
            changed.push(previous);
        }
        let growth = usize::from(changed.is_empty());
        if self.active + growth > QUEUE_LIMIT {
            let mut closed = self.evictable?;
            closed["ordinal"] = ordinal().into();
            closed["state"] = "closed".into();
            closed["resolvedAt"] = now.into();
            closed["resolvedBy"] = json!({"controllerId":"cyberdeck-broker","familyId":"cyberdeck-broker",
                "scope":{"kind":"fleet","scopeId":"local-broker"}});
            changed.push(closed);
        }
        stored["ordinal"] = ordinal().into();
        stored["receivedAt"] = now.into();
        stored["submissionHash"] = submission_hash.into();
        stored["state"] = "active".into();
        changed.push(stored);
        Some((changed, ack))
    }
}

fn merge(previous: &Value, next: &mut Value) {
    for field in ["evidenceRefs", "changedAssumptions"] {
        let merged = array(&previous[field])
            .iter()
            .chain(array(&next[field]))
            .map(text)
            .collect::<IndexSet<_>>();
        next[field] = Value::Array(
            merged
                .iter()
                .skip(merged.len().saturating_sub(16))
                .map(|&s| Value::from(s))
                .collect(),
        );
    }
    let mut facts = json!({});
    for source in [&previous["structuredFacts"], &next["structuredFacts"]] {
        if let Some(fields) = source.as_object() {
            for (key, value) in fields {
                facts[key] = value.clone();
            }
        }
    }
    // Object.entries enumerates array-index keys first, even if the second
    // input introduced that index. Cut the last 32 only after JS enumeration.
    if facts.as_object().is_some_and(|entries| entries.len() > 32) {
        let source = jsjson::stringify(&facts).expect("JSON facts");
        let ordered = jsjson::parse(&source).expect("serialized JSON facts");
        let entries = ordered.as_object().expect("merged fact record");
        facts = Value::Object(
            entries
                .iter()
                .skip(entries.len() - 32)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
    }
    // Preserve WorkerEventSchema property order when the new event did not
    // carry structuredFacts. A progress merge introduces it even if empty.
    let mut normalized = json!({});
    for (name, value) in next.as_object().expect("validated event") {
        if name == "evidenceRefs" {
            normalized["structuredFacts"] = facts.take();
        }
        if name != "structuredFacts" {
            normalized[name] = value.clone();
        }
    }
    *next = normalized;
}
