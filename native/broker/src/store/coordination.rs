use super::{Result, StoreError, append_synced, files, number, replay, require, string, wire};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(super) fn version_one(row: &Value) -> Result<()> {
    if row["schemaVersion"].as_f64().is_some_and(|v| v != 1.0) {
        return Err(StoreError::Invalid("SCHEMA_VERSION_UNSUPPORTED"));
    }
    Ok(())
}
pub(super) fn versions(row: &Value) -> Result<()> {
    version_one(row)?;
    match row {
        Value::Array(a) => a.iter().try_for_each(versions),
        Value::Object(o) => o.values().try_for_each(versions),
        _ => Ok(()),
    }
}

pub struct LeaseStore(PathBuf);
impl LeaseStore {
    pub fn new(state: &Path) -> Self {
        Self(state.join("control-plane/leases.jsonl"))
    }
    pub fn load(&self) -> Result<Vec<Value>> {
        let mut ids = super::seen_ids::SeenIds::default();
        let mut latest = IndexMap::new();
        replay(&self.0, false, |raw| {
            // The lease store checks nested versions only after stripping
            // unknown fields. Coordination and notification check the raw row.
            version_one(&raw)?;
            let mut row = wire::parse("lease", &raw)?;
            versions(&row)?;
            if !ids.insert(string(&row, "eventId")?)? {
                return Err(StoreError::Invalid("DUPLICATE_EVENT_ID"));
            }
            let key = string(&row["state"]["lease"], "leaseId")?.to_owned();
            latest.insert(key, row["state"].take());
            Ok(())
        })?;
        Ok(latest.into_values().collect())
    }
    pub fn append(&self, envelope: &Value) -> Result<()> {
        let row = wire::parse("lease", envelope)?;
        versions(&row)?;
        append_synced(&self.0, &row)
    }
}

#[derive(Debug, Default, Serialize)]
pub struct WorkerCoordinationState {
    pub subjects: Vec<Value>,
    pub events: Vec<Value>,
    pub checkpoints: Vec<Value>,
    pub audits: Vec<Value>,
    pub liveness: Vec<Value>,
    pub handoffs: Vec<Value>,
    pub receipts: Vec<Value>,
}
#[derive(Default)]
struct Replay {
    subjects: IndexMap<String, Value>,
    events: IndexMap<String, Value>,
    checkpoints: IndexMap<String, Value>,
    liveness: IndexMap<String, Value>,
    handoffs: IndexMap<String, Value>,
    receipts: IndexMap<String, Value>,
    audits: Vec<Value>,
    audited: HashMap<String, HashSet<String>>,
}
impl Replay {
    fn apply(&mut self, mut row: Value, evidence_only: bool) -> Result<()> {
        for field in [
            "subjects",
            "events",
            "checkpoints",
            "audits",
            "liveness",
            "handoffs",
            "receipts",
        ] {
            if evidence_only && !matches!(field, "subjects" | "events" | "audits") {
                continue;
            }
            let Value::Array(entries) = row[field].take() else {
                return Err(super::corrupt());
            };
            for entry in entries {
                let (map, key) = match field {
                    "subjects" => (&mut self.subjects, string(&entry, "subjectId")?.into()),
                    "events" => (&mut self.events, string(&entry, "eventId")?.into()),
                    "checkpoints" => (
                        &mut self.checkpoints,
                        format!(
                            "{}\0{}",
                            string(&entry, "workerId")?,
                            string(&entry, "correlationId")?
                        ),
                    ),
                    "liveness" => (
                        &mut self.liveness,
                        string(&entry["controller"], "controllerId")?.into(),
                    ),
                    "handoffs" => (&mut self.handoffs, string(&entry, "handoffId")?.into()),
                    "receipts" => (&mut self.receipts, string(&entry, "mutationId")?.into()),
                    _ => {
                        if evidence_only {
                            for key in ["actor", "priorController", "newController"] {
                                if let Some(id) = entry[key]["controllerId"].as_str() {
                                    self.audited
                                        .entry(id.into())
                                        .or_default()
                                        .insert(string(&entry, "subjectId")?.into());
                                }
                            }
                        } else {
                            self.audits.push(entry);
                        }
                        continue;
                    }
                };
                map.insert(key, entry);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CoordinationEvidence {
    pub subjects: Vec<Value>,
    pub events: Vec<Value>,
    pub audited_subjects: HashMap<String, HashSet<String>>,
}
fn owns(s: &Value, controller: &str) -> bool {
    s["lease"]["controller"]["controllerId"] == controller
        || s["origin"]["creatorControllerId"] == controller
}
impl CoordinationEvidence {
    pub fn has_ownership(&self, ids: &HashSet<String>, controller: &str) -> bool {
        self.subjects.iter().any(|s| {
            ids.contains(s["resources"]["sessionId"].as_str().unwrap_or_default())
                && owns(s, controller)
        })
    }
    pub fn select(
        &self,
        ids: &HashSet<String>,
        residents: &HashSet<String>,
        controller: Option<&str>,
    ) -> Value {
        let subjects: Vec<_> = self
            .subjects
            .iter()
            .filter(|s| {
                ids.contains(s["resources"]["sessionId"].as_str().unwrap_or_default())
                    || residents
                        .contains(s["origin"]["creatorSessionId"].as_str().unwrap_or_default())
                    || controller.is_some_and(|c| {
                        owns(s, c)
                            || self.audited_subjects.get(c).is_some_and(|set| {
                                set.contains(s["subjectId"].as_str().unwrap_or_default())
                            })
                    })
            })
            .collect();
        let selected: HashSet<_> = subjects
            .iter()
            .filter_map(|s| s["subjectId"].as_str())
            .collect();
        let events: Vec<_> = self
            .events
            .iter()
            .filter(|e| selected.contains(e["workerId"].as_str().unwrap_or_default()))
            .collect();
        json!({"subjects":subjects,"events":events})
    }
}

pub struct WorkerCoordinationStore {
    pub path: PathBuf,
    evidence: parking_lot::Mutex<super::ValidatedJournal<super::FullReplay<CoordinationEvidence>>>,
}
fn transactions(file: Option<&std::fs::File>, evidence: bool) -> Result<Replay> {
    let mut ids = super::seen_ids::SeenIds::default();
    let mut state = Replay::default();
    super::lines::visit_committed(file, |line, n| {
        let mut apply = || -> Result<()> {
            let raw = serde_json::from_str(line)?;
            versions(&raw)?;
            let row = wire::parse("coordination", &raw)?;
            if !ids.insert(string(&row, "transactionId")?)? {
                return Err(StoreError::Invalid("DUPLICATE_TRANSACTION_ID"));
            }
            state.apply(row, evidence)
        };
        apply().map_err(|e| e.at(n))
    })?;
    state
        .events
        .sort_by(|_, a, _, b| number(a, "ordinal").cmp(&number(b, "ordinal")));
    Ok(state)
}

fn project_evidence(file: Option<&std::fs::File>) -> Result<CoordinationEvidence> {
    let r = transactions(file, true)?;
    Ok(CoordinationEvidence {
        subjects: r.subjects.into_values().collect(),
        events: r.events.into_values().collect(),
        audited_subjects: r.audited,
    })
}
impl WorkerCoordinationStore {
    pub fn new(state: &Path) -> Self {
        let path = state.join("orchestration/worker-coordination-v1.jsonl");
        Self {
            evidence: parking_lot::Mutex::new(super::ValidatedJournal::new(
                &path,
                super::FullReplay(project_evidence),
            )),
            path,
        }
    }
    /// For an immutable copy, without creating a lock file or running maintenance.
    pub fn replay_copy(&self) -> Result<WorkerCoordinationState> {
        let file = files::optional(std::fs::File::open(&self.path))?;
        let r = transactions(file.as_ref(), false)?;
        Ok(WorkerCoordinationState {
            subjects: r.subjects.into_values().collect(),
            events: r.events.into_values().collect(),
            checkpoints: r.checkpoints.into_values().collect(),
            audits: r.audits,
            liveness: r.liveness.into_values().collect(),
            handoffs: r.handoffs.into_values().collect(),
            receipts: r.receipts.into_values().collect(),
        })
    }
    pub fn load(&self) -> Result<WorkerCoordinationState> {
        files::with_journal_exclusivity(&self.path, || self.replay_copy())
    }
    pub fn read_evidence(&self) -> Result<CoordinationEvidence> {
        files::with_journal_exclusivity(&self.path, || self.evidence.lock().read())
    }
    pub fn read_evidence_for(
        &self,
        ids: &HashSet<String>,
        residents: &HashSet<String>,
        controller: Option<&str>,
    ) -> Result<Value> {
        files::with_journal_exclusivity(&self.path, || {
            self.evidence
                .lock()
                .read_selected(|e| e.select(ids, residents, controller))
        })
    }
    pub fn has_evidence_ownership(&self, ids: &HashSet<String>, controller: &str) -> Result<bool> {
        files::with_journal_exclusivity(&self.path, || {
            self.evidence
                .lock()
                .read_selected(|e| e.has_ownership(ids, controller))
        })
    }
}

pub const WORKER_COORDINATION_MIGRATION_ID: &str = "0001-worker-coordination";
fn lifecycle(session: &Value) -> &'static str {
    match session["executionState"].as_str() {
        Some("starting") => "launching",
        Some("errored" | "failed") => "failed",
        Some("cancelled" | "exited") => {
            if session["exitCode"] == 0 {
                "done"
            } else {
                "stopped"
            }
        }
        _ => match session["attentionState"].as_str() {
            Some("working") => "working",
            Some("needs-input") => "waiting",
            Some("done") => "done",
            Some("failed") => "failed",
            Some("stopped") => "stopped",
            _ => "queued",
        },
    }
}

/// The owner supplies a durable controller resolver and registration port.
/// Never mint authority from a conversation UUID.
pub trait LegacyWorkerCoordination {
    fn get_subject(&self, id: &str) -> Option<&Value>;
    fn resolve_stable_controller(&mut self, parent: &str, session: &Value)
    -> Result<Option<Value>>;
    fn register_subject(&mut self, input: Value) -> Result<Value>;
}
pub fn migrate_legacy_worker_sessions(
    sessions: &[Value],
    port: &mut impl LegacyWorkerCoordination,
) -> Result<Value> {
    let mut migrated = 0;
    let mut already = 0;
    let mut orphaned = 0;
    for session in sessions {
        if session["kind"].as_str().is_some_and(|s| s != "worker") {
            continue;
        }
        let id = string(session, "id")?;
        if let Some(existing) = port.get_subject(id) {
            already += 1;
            if existing["lease"]["state"] == "orphaned" {
                orphaned += 1;
            }
            continue;
        }
        let parent = session["parentSessionId"].as_str();
        let controller = match parent {
            Some(p) => port.resolve_stable_controller(p, session)?,
            None => None,
        };
        let mut input = json!({
            "mutationId":format!("{WORKER_COORDINATION_MIGRATION_ID}:{id}"),
            "actor":{"controllerId":"cyberdeck-migration","familyId":"cyberdeck-migration","scope":{"kind":"fleet","scopeId":"local-broker"}},
            "subjectId":id,"subjectKind":"worker",
            "origin":{"creatorControllerId":controller.as_ref().and_then(|c|c["controllerId"].as_str()).unwrap_or("legacy-unresolved"),
                "taskId":id,"threadId":id,"createdAt":session["createdAt"]},
            "lifecycle":lifecycle(session),
            "resources":{"sessionId":id,"worktreePath":session["cwd"],"transcriptRef":format!("thread:{id}"),
                "resultStateRef":format!("session:{id}"),"eventStreamId":format!("worker:{id}")}
        });
        if let Some(p) = parent {
            input["origin"]["creatorSessionId"] = p.into();
        }
        if let Some(c) = controller {
            input["controller"] = c;
            input["reason"] = "legacy permanent binding replaced by stable controller lease".into();
        } else {
            input["reason"] = "legacy permanent binding unresolved; migrate as orphaned".into();
        }
        let result = port.register_subject(input)?;
        require(result.is_object())?;
        if result["idempotentReplay"] == true {
            already += 1;
        } else {
            migrated += 1;
        }
        if result["outcomes"][0]["code"] == "ORPHANED" {
            orphaned += 1;
        }
    }
    Ok(json!({"migrated":migrated,"alreadyMigrated":already,"orphaned":orphaned}))
}
