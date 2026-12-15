//! WorkerEventIndex selects only the last version of each event. Receipt and
//! sequence checks include inactive events, queue capacity does not.
use super::*;
use indexmap::IndexSet;

const WINDOW_MS: i64 = 60_000;
const QUEUE_LIMIT: usize = 256;

impl History {
    pub(super) fn rate_limited(&self, now: &str) -> bool {
        self.rate_floor.is_some_and(|earliest| {
            jsjson::date_parse_ms(now).is_some_and(|at| earliest > at - WINDOW_MS)
        })
    }

    /// The caller reserves ordinals before checkpoint validation, exactly as TS.
    pub(super) fn enqueue(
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
