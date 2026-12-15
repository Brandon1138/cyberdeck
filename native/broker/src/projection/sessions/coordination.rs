use super::{Result, Sessions, history::History, millis, text};
use crate::store::{
    WorkerCoordinationState,
    coordination::{LegacyWorkerCoordination, migrate_legacy_worker_sessions},
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use uuid::Uuid;

const GRACE_MS: i64 = 15_000;

fn bounded_key(key: &str) -> String {
    const MAX: usize = 256 - "orchestrator:".len();
    if key.encode_utf16().count() <= MAX {
        return key.to_owned();
    }
    let head: Vec<_> = key
        .encode_utf16()
        .take(MAX - ":sha256:".len() - 64)
        .collect();
    format!(
        "{}:sha256:{}",
        String::from_utf16_lossy(&head),
        hex::encode(Sha256::digest(key))
    )
}

/// Same total derivation for primary, peer and resident. Only the family
/// uses the primary key. Never grant a peer its primary's controller id.
pub fn orchestrator_controller(binding: &Value) -> Value {
    let key = text(&binding["key"]);
    let family = if binding["kind"] == "peer" {
        key.rsplit_once(":peer:")
            .filter(|(_, suffix)| super::valid_uuid(suffix))
            .map_or(key, |(parent, _)| parent)
    } else {
        key
    };
    let scope_id = bounded_key(key);
    let scope = if binding["scope"]["kind"] == "fleet" {
        json!({"kind":"fleet","scopeId":scope_id})
    } else {
        json!({"kind":"worktree","scopeId":scope_id,"worktreePath":binding["scope"]["cwd"]})
    };
    json!({"controllerId":format!("orchestrator:{scope_id}"),
        "familyId":format!("orchestrator:{}",bounded_key(family)), "scope":scope})
}

pub(super) fn owner(b: &Value) -> Value {
    let mut out = json!({"sessionId":b["sessionId"],"controllerId":orchestrator_controller(b)["controllerId"]});
    if b["kind"] == "peer" && b.get("createdBy").is_some() {
        out["createdBy"] = json!({"sessionId":b["createdBy"]["sessionId"]});
    }
    out
}

// Migration sees original lifecycle labels, before registry recovery.
pub(super) fn legacy_record(row: &Value) -> Value {
    [
        "id",
        "kind",
        "cwd",
        "parentSessionId",
        "createdAt",
        "executionState",
        "attentionState",
        "exitCode",
    ]
    .into_iter()
    .filter_map(|k| row.get(k).map(|v| (k.to_owned(), v.clone())))
    .collect()
}

struct Legacy<'a> {
    sessions: &'a Sessions,
    existing: HashMap<&'a str, &'a Value>,
    additions: Vec<Value>,
}
impl LegacyWorkerCoordination for Legacy<'_> {
    fn get_subject(&self, id: &str) -> Option<&Value> {
        self.existing.get(id).copied()
    }
    fn resolve_stable_controller(&mut self, parent: &str, _: &Value) -> Result<Option<Value>> {
        Ok(self
            .sessions
            .owners
            .iter()
            .find(|b| b["sessionId"] == parent)
            .map(orchestrator_controller))
    }
    fn register_subject(&mut self, input: Value) -> Result<Value> {
        self.additions.push(input);
        Ok(json!({}))
    }
}

pub(super) fn migrate(sessions: &Sessions, state: &mut WorkerCoordinationState) -> Result<()> {
    let mut legacy = Legacy {
        sessions,
        additions: vec![],
        existing: state
            .subjects
            .iter()
            .map(|s| (text(&s["subjectId"]), s))
            .collect(),
    };
    migrate_legacy_worker_sessions(&sessions.legacy, &mut legacy)?;
    for mut item in legacy.additions {
        // This is a display projection, never a usable lease or credential.
        let mut lease = json!({"state":"orphaned"});
        if let Some(c) = item.get("controller") {
            lease = json!({"state":"active","controller":c});
        }
        item["lease"] = lease;
        state.audits.push(
            json!({"operation":"register","actor":item["actor"],"auditId":Uuid::new_v4(),
            "subjectId":item["subjectId"],"occurredAt":sessions.started_at}),
        );
        state.subjects.push(item);
    }
    Ok(())
}

struct View {
    row: Value,
    deadline: Option<i64>,
    terminal: bool,
}

pub(super) struct Coordination {
    pub pending: Mutex<Option<History>>,
    workers: Vec<View>,
    pub budgets: HashMap<String, Value>,
}

// OrchestratorSessionLiveness observes a missing process at startup. A
// previously confirmed disconnect keeps its original, fixed grace horizon.
fn deadlines(sessions: &Sessions, observations: &[Value]) -> HashMap<String, Option<i64>> {
    let mut result = HashMap::new();
    let startup = millis(&Value::from(sessions.started_at.as_str())).unwrap_or_default();
    let old: HashMap<_, _> = observations
        .iter()
        .map(|r| (text(&r["controller"]["controllerId"]), r))
        .collect();
    for (&id, &o) in &old {
        if o.get("session").is_some() {
            let since = if o["state"] == "disconnected" {
                millis(&o["observedAt"]).unwrap_or(startup)
            } else {
                startup
            };
            result.insert(id.to_owned(), Some(since + GRACE_MS));
        }
    }
    for b in &sessions.owners {
        let c = orchestrator_controller(b);
        let id = text(&c["controllerId"]);
        let previous = old.get(id).copied().unwrap_or(&Value::Null);
        let record = sessions.record(text(&b["sessionId"]));
        let generation = record
            .and_then(|r| r["generation"].as_u64())
            .or_else(|| previous["session"]["generation"].as_u64())
            .unwrap_or(1);
        let connected = record.is_some_and(|r| r["exitCode"].is_null() && b["kind"] != "resident");
        let unchanged = previous["state"] == "disconnected"
            && previous["session"]["sessionId"] == b["sessionId"]
            && previous["session"]["generation"] == generation;
        let expired = result
            .get(id)
            .is_some_and(|d| d.is_some_and(|t| t <= startup));
        if !expired && (connected || !unchanged) {
            result.insert(id.to_owned(), (!connected).then_some(startup + GRACE_MS));
        }
    }
    result
}

impl Coordination {
    pub fn new(sessions: &Sessions, mut history: History) -> Result<Self> {
        let state = &mut history.state;
        migrate(sessions, state)?;
        let observed = deadlines(sessions, &state.liveness);
        let external: HashMap<_, _> = state
            .liveness
            .iter()
            .filter(|o| o["state"] == "disconnected")
            .filter_map(|o| {
                Some((
                    text(&o["controller"]["controllerId"]),
                    millis(&o["observedAt"])? + GRACE_MS,
                ))
            })
            .collect();
        let mut workers = Vec::new();
        let mut budgets = HashMap::new();
        for subject in &state.subjects {
            if subject.get("budget").is_some() {
                budgets.insert(
                    text(&subject["subjectId"]).into(),
                    subject["budget"].clone(),
                );
            }
            if subject["subjectKind"] != "worker" || subject["resources"]["sessionId"].is_null() {
                continue;
            }
            let lease = &subject["lease"];
            let terminal = matches!(text(&subject["lifecycle"]), "done" | "failed" | "stopped");
            let origin: Value = [
                "creatorControllerId",
                "creatorSessionId",
                "taskId",
                "waveId",
                "threadId",
                "createdAt",
            ]
            .into_iter()
            .filter_map(|k| subject["origin"].get(k).map(|v| (k.to_owned(), v.clone())))
            .collect();
            let mut row = json!({"sessionId":subject["resources"]["sessionId"],
                "subjectId":subject["subjectId"],"origin":origin});
            let mut deadline = None;
            if matches!(text(&lease["state"]), "active" | "contested")
                && let Some(c) = lease.get("controller")
            {
                let id = text(&c["controllerId"]);
                row["currentController"] = json!({"controllerId":id,"familyId":c["familyId"],
                    "scope":format!("{}:{}",text(&c["scope"]["kind"]),text(&c["scope"]["scopeId"]))});
                deadline = observed.get(id).copied().unwrap_or_else(|| {
                    millis(&lease["expiresAt"])
                        .into_iter()
                        .chain(external.get(id).copied())
                        .min()
                });
            }
            row["leaseHealth"] = lease["state"].clone();
            row["orphaned"] = (lease["state"] == "orphaned").into();
            row["adoptable"] =
                (!terminal && matches!(text(&lease["state"]), "orphaned" | "expired")).into();
            workers.push(View {
                row,
                deadline,
                terminal,
            });
        }
        // Keep only attribution data for the pending projection. In particular
        // it must not need a lease or any controller credentials.
        state.receipts.clear();
        state.checkpoints.clear();
        state.liveness.clear();
        for subject in &mut state.subjects {
            if let Some(fields) = subject.as_object_mut() {
                fields.retain(|name, _| {
                    matches!(
                        name.as_str(),
                        "subjectId" | "subjectKind" | "resources" | "budget"
                    )
                });
            }
        }
        Ok(Self {
            pending: Mutex::new(Some(history)),
            workers,
            budgets,
        })
    }

    pub fn next_deadline(&self, now: i64) -> Option<i64> {
        self.workers
            .iter()
            .filter_map(|v| v.deadline)
            .filter(|t| *t > now)
            .min()
    }

    pub fn views(&self, now: i64) -> Vec<Value> {
        self.workers
            .iter()
            .map(|v| {
                let mut row = v.row.clone();
                if v.deadline.is_some_and(|t| now >= t) {
                    if let Some(fields) = row.as_object_mut() {
                        fields.shift_remove("currentController");
                    }
                    row["leaseHealth"] = "orphaned".into();
                    row["orphaned"] = true.into();
                    row["adoptable"] = (!v.terminal).into();
                }
                row
            })
            .collect()
    }
}
