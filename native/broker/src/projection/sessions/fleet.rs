use super::{Result, SessionList as Sessions, number, rows, text};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

const VALIDATE_MS: i64 = 2_000;

struct Published {
    version: String,
    snapshot: Arc<Value>,
    delta: Option<Arc<Value>>,
}

// Keep publication and clock selection under the Fleet lock. Readers waiting
// to send a reply share its large immutable body, never its connection state.
pub(crate) struct FleetReply {
    body: Body,
    validate_in_ms: i64,
}

enum Body {
    Unchanged(String),
    Delta(Arc<Value>),
    Full(String, Arc<Value>),
}

impl FleetReply {
    pub(crate) fn into_value(self) -> Value {
        let mut reply = match self.body {
            Body::Unchanged(version) => json!({"kind":"unchanged","version":version}),
            Body::Delta(delta) => Arc::unwrap_or_clone(delta),
            Body::Full(version, snapshot) => {
                let mut out = json!({"kind":"full","version":version});
                out["snapshot"] = Arc::unwrap_or_clone(snapshot);
                out
            }
        };
        reply["validateInMs"] = self.validate_in_ms.into();
        reply
    }
}

pub(super) struct Fleet {
    generation: Option<crate::projection::shared::Generation>,
    live: Option<(u64, i64)>,
    epoch: Uuid,
    revision: u64,
    current: Option<Published>,
    validate_at: i64,
    lease_deadline: Option<i64>,
}

impl Default for Fleet {
    fn default() -> Self {
        Self {
            generation: None,
            live: None,
            epoch: Uuid::new_v4(),
            revision: 0,
            current: None,
            validate_at: 0,
            lease_deadline: None,
        }
    }
}

impl Fleet {
    pub fn read(
        &mut self,
        model: &Sessions,
        projects: Value,
        base: Option<&str>,
        retained: &mut Option<String>,
        clock: impl Fn() -> i64,
    ) -> Result<FleetReply> {
        let matched = base.is_some() && base == retained.as_deref();
        let generation = crate::projection::shared::Generation {
            catalog: model.0.generation,
            replay: model
                .0
                .shared
                .generation(crate::projection::shared::Cache::Replay),
        };
        let custody = model.0.custody()?;
        let live = (!model.1.rows.is_empty()).then_some(model.1.revision);
        let now = clock();
        let validate = self.generation != Some(generation) || !matched || now >= self.validate_at;
        let renew = validate && self.lease_deadline.is_some_and(|t| now >= t);
        if self.generation != Some(generation)
            || self.live != live
            || self.current.is_none()
            || renew
            || self
                .current
                .as_ref()
                .is_some_and(|c| c.snapshot["projects"] != projects)
        {
            self.generation = Some(generation);
            self.live = live;
            let views = custody.views(now);
            self.lease_deadline = custody.next_deadline(now);
            let snapshot = snapshot(model, views, projects);
            if self
                .current
                .as_ref()
                .is_none_or(|c| *c.snapshot != snapshot)
            {
                self.revision += 1;
                let version = format!("{}:{}", self.epoch, self.revision);
                let delta = self
                    .current
                    .as_ref()
                    .and_then(|old| delta(old, &version, &snapshot));
                self.current = Some(Published {
                    version,
                    snapshot: Arc::new(snapshot),
                    delta: delta.map(Arc::new),
                });
            }
        }
        if validate {
            self.validate_at = now + VALIDATE_MS;
        }
        let current = self.current.as_ref().expect("published on first read");
        let body = if matched && base == Some(&current.version) {
            Body::Unchanged(current.version.clone())
        } else if matched
            && let Some(delta) = &current.delta
            && delta["baseVersion"].as_str() == base
        {
            Body::Delta(delta.clone())
        } else {
            Body::Full(current.version.clone(), current.snapshot.clone())
        };
        let validate_in_ms = (self.validate_at - clock()).max(0);
        *retained = Some(current.version.clone());
        Ok(FleetReply {
            body,
            validate_in_ms,
        })
    }
}

// Only the immediately preceding published snapshot can be a delta base.
fn delta(old: &Published, version: &str, snapshot: &Value) -> Option<Value> {
    let before = rows(&old.snapshot["threads"]);
    let after = rows(&snapshot["threads"]);
    if after.is_empty()
        || old.snapshot.get("projectionNotice") != snapshot.get("projectionNotice")
        || old.snapshot.get("projects").is_some() && snapshot.get("projects").is_none()
    {
        return None;
    }
    let mut previous: HashMap<_, _> = before
        .iter()
        .enumerate()
        .map(|(i, row)| (text(&row["record"]["id"]), (i, row)))
        .collect();
    let mut upsert = vec![];
    let mut reordered = false;
    for (i, row) in after.iter().enumerate() {
        let prior = previous.remove(text(&row["record"]["id"]));
        reordered |= prior.is_none_or(|(index, _)| index != i);
        if prior.is_none_or(|(_, old)| old != row) {
            upsert.push(row);
        }
    }
    if (upsert.len() + previous.len()) * 2 > after.len() {
        return None;
    }
    let remove: Vec<_> = before
        .iter()
        .filter(|row| previous.contains_key(text(&row["record"]["id"])))
        .map(|row| &row["record"]["id"])
        .collect();
    let mut delta = json!({"kind":"delta","baseVersion":old.version,"version":version,
        "upsert":upsert,"remove":remove,"currentLayout":"sessions"});
    if reordered || !remove.is_empty() {
        delta["order"] = after
            .iter()
            .map(|row| row["record"]["id"].clone())
            .collect();
    }
    if old.snapshot["nativeAgentNotice"] != snapshot["nativeAgentNotice"] {
        delta["nativeAgentNotice"] = snapshot["nativeAgentNotice"].clone();
    }
    if old.snapshot["projects"] != snapshot["projects"] {
        delta["projects"] = snapshot["projects"].clone()
    }
    Some(delta)
}

fn snapshot(model: &Sessions, views: Vec<Value>, projects: Value) -> Value {
    let owners = model.0.ownership();
    let owners: HashMap<_, _> = rows(&owners)
        .iter()
        .map(|o| (text(&o["sessionId"]), o))
        .collect();
    let mut custody: HashMap<_, _> = views
        .into_iter()
        .map(|v| (text(&v["sessionId"]).to_owned(), v))
        .collect();
    let mut codex = false;
    let threads: Vec<_> = model
        .rows()
        .map(|(id, s)| {
            codex |= s.record["provider"] == "codex";
            let compact: Value = s
                .record
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        "launchRecord" | "providerInstructions" | "imageAttachments"
                    )
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let mut thread = json!({"record":compact});
            if let Some(view) = resident_view(&model.0.resident, id) {
                if view["canonical"] == true {
                    thread["record"]["name"] = format!("Strigoi #{}", view["incarnation"]).into();
                }
                thread["strigoi"] = view;
            }
            thread["workerTruth"] = s.truth.clone();
            thread["runtimePresence"] = if model.1.rows.contains_key(id) {
                "present"
            } else if s.record["exitCode"].is_null() {
                "unknown"
            } else {
                "absent"
            }
            .into();
            if let Some(v) = custody.remove(id) {
                thread["coordination"] = v
            }
            if let Some(o) = owners.get(id.as_str()) {
                thread["controllerId"] = o["controllerId"].clone();
                if let Some(v) = o.get("createdBy") {
                    thread["createdBy"] = v.clone()
                }
            }
            thread
        })
        .collect();
    let mut snapshot = json!({"currentLayout":"sessions"});
    snapshot["threads"] = Value::Array(threads);
    // No provider HOME is consulted in shadow mode.
    if codex {
        snapshot["nativeAgentNotice"] = "Native worker observation unavailable".into()
    }
    snapshot["projects"] = projects;
    snapshot
}

fn resident_view(state: &Value, id: &str) -> Option<Value> {
    let active = &state["activeBinding"]["sessionId"];
    let canonical = active == id;
    if !canonical
        && !rows(&state["retainedSessionIds"])
            .iter()
            .any(|key| key == id)
    {
        return None;
    }
    let transition = &state["transition"];
    let mut out = json!({"canonical":canonical});
    if canonical {
        out["incarnation"] = state["incarnation"].clone();
        if !transition.is_null() {
            let phase = text(&transition["phase"]);
            let action = if let Some(detail) = state["hold"].get("detail") {
                detail.clone()
            } else if let Some(t) = transition["nextAttemptAt"].as_str() {
                format!("Retry after {t}").into()
            } else if transition["adoptionDeferred"] == true {
                "Waiting for meaningful input; packet adoption remains pending".into()
            } else {
                format!("Reconcile {phase}").into()
            };
            let mut recovery = json!({"phase":phase,"ownership":"unknown"});
            if let Some(at) = transition["adoptionTurn"]
                .get("startedAt")
                .or_else(|| transition.get("launchStartedAt"))
            {
                recovery["lastAttemptAt"] = at.clone();
            }
            recovery["nextAction"] = action;
            out["recovery"] = recovery;
        }
    } else if let Some(identity) = std::iter::once(transition)
        .chain(rows(&state["successionHistory"]))
        .flat_map(|t| [&t["predecessor"], &t["successor"]])
        .find(|i| i["sessionId"] == id)
    {
        out["incarnation"] = identity["incarnation"].clone();
    }
    let target = state["activeBinding"]
        .get("sessionId")
        .unwrap_or(&transition["successor"]["sessionId"]);
    let adopted = rows(&state["continuityReceipts"]).iter().any(|r| {
        let ident = &r["adoption"]["identity"];
        !ident.is_null()
            && ident["sessionId"] == *target
            && ident["generation"] == state["activeGeneration"]
            && r["packet"]["sha256"] == transition["packet"]["sha256"]
    });
    out["desired"] = state["desired"].clone();
    out["readiness"] = if state.get("selection").is_some() {
        "held"
    } else {
        "unconfigured"
    }
    .into();
    out["adoption"] = if adopted {
        "acknowledged"
    } else if state.get("latestPacket").is_some() || number(&state["incarnation"]) > 1 {
        "pending"
    } else {
        "not-required"
    }
    .into();
    if let Some(hold) = state.get("hold") {
        out["hold"] = hold.clone()
    }
    out["continuationHolds"] = json!(rows(&state["continuationHolds"]));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        jsjson,
        projection::{context::ReadContext, sessions::Sessions},
    };
    use std::sync::Arc;

    #[test]
    fn retained_base_removal_and_order_only_replies_match_typescript() {
        let expected = jsjson::parse(include_str!(
            "../../../tests/oracles/p2-replay/expected.json"
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let sessions = Sessions::open_writable(Arc::new(ReadContext {
            state_dir: dir.path().to_owned(),
        }))
        .unwrap();
        let key = |n: u8| format!("00000000-0000-4000-8000-00000000000{n}");
        let insert = |id: &str| {
            sessions.shared.committed_record(
                id,
                Some(&json!({
                    "id":id, "kind":"worker", "executionState":"exited","exitCode":0
                })),
            )
        };
        for n in 0..4 {
            insert(&key(n));
        }
        let mut fleet = Fleet::default();
        let epoch = fleet.epoch.to_string();
        let mut retained = None;
        let mut poll = |at| {
            let base = retained.clone();
            let view = sessions.list_snapshot().unwrap();
            fleet
                .read(&view, json!([]), base.as_deref(), &mut retained, || at)
                .unwrap()
        };
        // A slow reader may render after multiple subsequent publications.
        // Neither the selected version nor its delta or deadline may drift.
        let full = poll(0);
        let local = sessions.local_reply(42).unwrap();
        sessions.shared.committed_record(&key(3), None);
        let removed = poll(2001);
        for n in [1, 0] {
            sessions.shared.committed_record(&key(n), None);
            insert(&key(n));
        }
        let reordered = poll(4002).into_value();
        let removed = removed.into_value();
        let full = full.into_value();
        assert_eq!(full["kind"], "full");
        assert_eq!(full["version"], removed["baseVersion"]);
        assert_eq!(full["snapshot"]["threads"].as_array().unwrap().len(), 4);
        assert_eq!(full["validateInMs"], VALIDATE_MS);
        let workers = local();
        assert_eq!(workers["cursor"], 42);
        assert_eq!(workers["workers"].as_array().unwrap().len(), 4);
        let bytes = jsjson::stringify(&json!([removed, reordered]))
            .unwrap()
            .replace(&epoch, "<epoch>");
        assert_eq!(bytes, jsjson::stringify(&expected["fleet"]).unwrap());
    }

    #[test]
    fn optional_metadata_and_majority_follow_fleet_publish() {
        let threads = json!([{"record":{"id":"a"}},{"record":{"id":"b"}}]);
        let old = Published {
            version: "base".into(),
            snapshot: Arc::new(
                json!({"threads":threads, "projects":[], "nativeAgentNotice":"old"}),
            ),
            delta: None,
        };
        let update = |s: Value| delta(&old, "next", &s);
        assert!(update(json!({"threads":threads})).is_none());
        assert!(
            update(json!({"threads":threads,"projects":[],"projectionNotice":"new"})).is_none()
        );
        assert!(update(json!({"threads":[],"projects":[]})).is_none());
        let mut next = json!({"threads":threads,"projects":["/new"]});
        next["threads"][0]["record"]["name"] = "rename".into();
        let reply = update(next.clone()).unwrap();
        assert_eq!(reply.get("nativeAgentNotice"), Some(&Value::Null));
        assert_eq!(reply["projects"], next["projects"]);
        assert!(reply.get("order").is_none());
        next["threads"][1]["record"]["name"] = "second".into();
        assert!(update(next).is_none());
    }
}
