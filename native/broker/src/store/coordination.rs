use super::coordination_write::sqlite;
pub(crate) use super::replay::CoordinationCursor;
use super::{
    JournalFold, Result, append_synced, files, number, replay::Log, require, string, wire,
};
use crate::jsjson::{self, Document};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub struct LeaseStore(PathBuf);
impl LeaseStore {
    pub fn new(state: &Path) -> Self {
        Self(state.join("control-plane/leases.jsonl"))
    }
    pub fn load(&self) -> Result<Vec<Value>> {
        let mut ids = super::seen_ids::SeenIds::default();
        let mut latest = IndexMap::new();
        super::complete_jsonl_lines(&self.0, |line, n| {
            let mut row = Log::Lease.record(line, n, &mut ids)?;
            let key = string(&row["state"]["lease"], "leaseId")?.to_owned();
            latest.insert(key, row["state"].take());
            Ok(())
        })?;
        Ok(latest.into_values().collect())
    }
    pub fn append(&self, envelope: &Value) -> Result<()> {
        let row = wire::parse("lease", envelope)?;
        Log::Lease.versions(&row, None)?;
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
impl WorkerCoordinationState {
    /// Read projections that only need the other six arrays can release
    /// arbitrary receipt results without serde_json's recursive Value drop.
    /// Keep the public fields movable independently by avoiding a Drop impl.
    pub fn discard_receipts(&mut self) {
        self.receipts.drain(..).for_each(jsjson::discard);
    }
}
/// What a replay keeps. `Activity` holds only the fields the startup activity
/// reconcile reads, so recovery never materializes receipts or full audits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Full,
    Evidence,
    Activity,
}

const ACTIVITY_AUDIT: &[&str] = &["auditId", "subjectId", "operation", "actor", "occurredAt"];
const ACTIVITY_EVENT: &[&str] = &[
    "eventId",
    "workerId",
    "ordinal",
    "submissionHash",
    "timestamp",
    "controllerLeaseVersion",
    "state",
    "resolvedAt",
    "resolvedBy",
];

/// Move the named top-level keys (only those present) into a new object.
fn pick(mut entry: Value, keys: &[&str]) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(map) = entry.as_object_mut() {
        for key in keys {
            if let Some(value) = map.remove(*key) {
                out.insert((*key).to_owned(), value);
            }
        }
    }
    jsjson::discard(entry);
    Value::Object(out)
}

/// A subject reduced to its id, kind, session and budget unit.
fn activity_subject(mut entry: Value) -> Value {
    let session = entry.pointer_mut("/resources/sessionId").map(Value::take);
    let unit = entry
        .pointer_mut("/budget/declaration/allocation/unit")
        .map(Value::take);
    let mut out = pick(entry, &["subjectId", "subjectKind"]);
    if let Some(id) = session {
        out["resources"] = json!({ "sessionId": id });
    }
    if let Some(unit) = unit {
        out["budget"] = json!({ "declaration": { "allocation": { "unit": unit } } });
    }
    out
}

#[derive(Default)]
struct Replay {
    subjects: IndexMap<String, Value>,
    events: IndexMap<String, Value>,
    checkpoints: IndexMap<String, Value>,
    liveness: IndexMap<String, Value>,
    handoffs: IndexMap<String, Value>,
    receipts: IndexMap<String, Document>,
    audits: Vec<Value>,
    audited: HashMap<String, HashSet<String>>,
}
impl Replay {
    fn apply(&mut self, mut row: Value, mode: Mode) -> Result<()> {
        let evidence_only = mode == Mode::Evidence;
        for field in [
            "subjects",
            "events",
            "checkpoints",
            "audits",
            "liveness",
            "handoffs",
            "receipts",
        ] {
            if (evidence_only && !matches!(field, "subjects" | "events" | "audits"))
                || (mode == Mode::Activity
                    && !matches!(field, "subjects" | "events" | "audits" | "handoffs"))
            {
                jsjson::discard(row[field].take());
                continue;
            }
            let Value::Array(entries) = row[field].take() else {
                return Err(super::corrupt());
            };
            for entry in entries {
                let entry = match (mode, field) {
                    (Mode::Activity, "subjects") => activity_subject(entry),
                    (Mode::Activity, "events") => pick(entry, ACTIVITY_EVENT),
                    (Mode::Activity, "audits") => pick(entry, ACTIVITY_AUDIT),
                    _ => entry,
                };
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
                    "receipts" => {
                        self.receipts
                            .insert(string(&entry, "mutationId")?.into(), Document(entry));
                        continue;
                    }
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
        select_evidence(
            self.subjects.iter(),
            self.events.iter(),
            &self.audited_subjects,
            ids,
            residents,
            controller,
        )
    }
}

fn select_evidence<'a>(
    subjects: impl Iterator<Item = &'a Value>,
    events: impl Iterator<Item = &'a Value>,
    audited: &HashMap<String, HashSet<String>>,
    ids: &HashSet<String>,
    residents: &HashSet<String>,
    controller: Option<&str>,
) -> Value {
    let subjects: Vec<_> = subjects
        .filter(|s| {
            ids.contains(s["resources"]["sessionId"].as_str().unwrap_or_default())
                || residents.contains(s["origin"]["creatorSessionId"].as_str().unwrap_or_default())
                || controller.is_some_and(|c| {
                    owns(s, c)
                        || audited.get(c).is_some_and(|set| {
                            set.contains(s["subjectId"].as_str().unwrap_or_default())
                        })
                })
        })
        .collect();
    let selected: HashSet<_> = subjects
        .iter()
        .filter_map(|s| s["subjectId"].as_str())
        .collect();
    let mut events: Vec<_> = events
        .filter(|e| selected.contains(e["workerId"].as_str().unwrap_or_default()))
        .collect();
    events.sort_by_key(|event| number(event, "ordinal"));
    json!({"subjects":subjects,"events":events})
}

pub struct WorkerCoordinationStore {
    pub path: PathBuf,
    evidence: parking_lot::Mutex<super::ValidatedJournal<EvidenceFold>>,
    sql_evidence: parking_lot::Mutex<Option<(super::lines::Version, EvidenceIndex)>>,
}
fn transactions(path: &Path, file: Option<&std::fs::File>, mode: Mode) -> Result<Replay> {
    let mut ids = super::seen_ids::SeenIds::default();
    let mut state = Replay::default();
    super::lines::visit_committed(file, |line, n| {
        let row = Log::Coordination(path).record(line, n, &mut ids)?;
        state.apply(row, mode)
    })?;
    state
        .events
        .sort_by(|_, a, _, b| number(a, "ordinal").cmp(&number(b, "ordinal")));
    Ok(state)
}

struct EvidenceFold(PathBuf);
#[derive(Default)]
struct EvidenceIndex {
    ids: super::seen_ids::SeenIds,
    replay: Replay,
}
impl JournalFold for EvidenceFold {
    type State = EvidenceIndex;
    fn fold(&self, state: &mut EvidenceIndex, line: &str, n: usize) -> Result<()> {
        #[cfg(test)]
        if n == 1 {
            EVIDENCE_REPLAYS.set(EVIDENCE_REPLAYS.get() + 1);
        }
        let row = Log::Coordination(&self.0).record(line, n, &mut state.ids)?;
        state.replay.apply(row, Mode::Evidence)
    }
}
#[cfg(test)]
thread_local! {
    pub(crate) static EVIDENCE_REPLAYS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
impl WorkerCoordinationStore {
    pub fn new(state: &Path) -> Self {
        let path = state.join("orchestration/worker-coordination-v1.jsonl");
        Self {
            sql_evidence: Default::default(),
            evidence: parking_lot::Mutex::new(super::ValidatedJournal::new(
                &path,
                EvidenceFold(path.clone()),
            )),
            path,
        }
    }
    /// For an immutable copy, without creating a lock file or running maintenance.
    pub fn replay_copy(&self) -> Result<WorkerCoordinationState> {
        self.replay_mode(Mode::Full)
    }
    fn replay_mode(&self, mode: Mode) -> Result<WorkerCoordinationState> {
        let r = if let Some(selection) = sqlite::selected(&self.path)? {
            let db = selection.reader(&self.path)?;
            let mut replay = Replay::default();
            db.validate_rows(|_, _, row| replay.apply(row.into_value(), mode))?;
            replay
                .events
                .sort_by(|_, a, _, b| number(a, "ordinal").cmp(&number(b, "ordinal")));
            replay
        } else {
            let file = files::optional(std::fs::File::open(&self.path))?;
            transactions(&self.path, file.as_ref(), mode)?
        };
        Ok(WorkerCoordinationState {
            subjects: r.subjects.into_values().collect(),
            events: r.events.into_values().collect(),
            checkpoints: r.checkpoints.into_values().collect(),
            audits: r.audits,
            liveness: r.liveness.into_values().collect(),
            handoffs: r.handoffs.into_values().collect(),
            receipts: r.receipts.into_values().map(Document::into_value).collect(),
        })
    }
    pub fn load(&self) -> Result<WorkerCoordinationState> {
        files::with_journal_exclusivity(&self.path, || self.replay_copy())
    }
    /// Startup activity reconcile: subjects, events and audits reduced to the
    /// fields it reads, handoffs whole, no receipts, checkpoints or liveness.
    /// Same validation and ordering as [`Self::load`] at a fraction of its peak.
    pub fn load_for_activity(&self) -> Result<WorkerCoordinationState> {
        files::with_journal_exclusivity(&self.path, || self.replay_mode(Mode::Activity))
    }
    // Keep all evidence, including audited past ownership, on the same cut
    // as the current event revisions. Called inside the journal lock.
    fn with_evidence<T>(&self, cut: bool, read: impl FnOnce(&EvidenceIndex) -> T) -> Result<T> {
        let Some(selection) = sqlite::selected(&self.path)? else {
            return if cut {
                self.evidence.lock().read_cut(read)
            } else {
                self.evidence.lock().read_selected(read)
            };
        };
        let db = selection.reader(&self.path)?;
        let mut cached = self.sql_evidence.lock();
        if cached
            .as_ref()
            .is_none_or(|(stamp, _)| *stamp != db.version())
        {
            let mut index = EvidenceIndex::default();
            db.validate_rows(|_, _, row| index.replay.apply(row.into_value(), Mode::Evidence))?;
            *cached = Some((db.version(), index));
        }
        let value = read(&cached.as_ref().ok_or_else(super::corrupt)?.1);
        db.check()?;
        Ok(value)
    }
    pub fn read_evidence(&self) -> Result<CoordinationEvidence> {
        files::with_journal_exclusivity(&self.path, || {
            self.with_evidence(false, |e| {
                let mut events: Vec<_> = e.replay.events.values().cloned().collect();
                events.sort_by_key(|event| number(event, "ordinal"));
                CoordinationEvidence {
                    subjects: e.replay.subjects.values().cloned().collect(),
                    events,
                    audited_subjects: e.replay.audited.clone(),
                }
            })
        })
    }
    pub fn read_evidence_for(
        &self,
        ids: &HashSet<String>,
        residents: &HashSet<String>,
        controller: Option<&str>,
    ) -> Result<Value> {
        files::with_journal_exclusivity(&self.path, || {
            self.with_evidence(false, |index| {
                let r = &index.replay;
                select_evidence(
                    r.subjects.values(),
                    r.events.values(),
                    &r.audited,
                    ids,
                    residents,
                    controller,
                )
            })
        })
    }
    // Both the initial ownership links and the resulting event selection
    // come from the same validation. No second replay or lock acquisition.
    pub(super) fn linked_evidence(
        &self,
        ids: &mut HashSet<String>,
        residents: &HashSet<String>,
        controller: Option<&str>,
        expand: impl FnOnce(&mut HashSet<String>),
    ) -> Result<Value> {
        files::with_journal_exclusivity(&self.path, || {
            self.with_evidence(true, |index| {
                let r = &index.replay;
                let initial = select_evidence(
                    r.subjects.values(),
                    std::iter::empty(),
                    &r.audited,
                    ids,
                    residents,
                    controller,
                );
                for subject in super::list(&initial, "subjects") {
                    if let Some(id) = subject["resources"]["sessionId"].as_str() {
                        ids.insert(id.to_owned());
                    }
                }
                expand(ids);
                select_evidence(
                    r.subjects.values(),
                    r.events.values(),
                    &r.audited,
                    ids,
                    residents,
                    controller,
                )
            })
        })
    }
    pub fn has_evidence_ownership(&self, ids: &HashSet<String>, controller: &str) -> Result<bool> {
        files::with_journal_exclusivity(&self.path, || {
            self.with_evidence(false, |e| {
                e.replay.subjects.values().any(|s| {
                    ids.contains(s["resources"]["sessionId"].as_str().unwrap_or_default())
                        && owns(s, controller)
                })
            })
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

#[cfg(test)]
mod activity_mode_tests {
    use super::*;

    /// Every field the startup activity projection reads, per row kind.
    fn projected(state: &WorkerCoordinationState) -> Value {
        let subjects: Vec<_> = state
            .subjects
            .iter()
            .map(|s| {
                json!([
                    s["subjectId"],
                    s["subjectKind"],
                    s["resources"]["sessionId"],
                    s["budget"]["declaration"]["allocation"]["unit"]
                ])
            })
            .collect();
        let audits: Vec<_> = state
            .audits
            .iter()
            .map(|a| {
                json!([
                    a["auditId"],
                    a["subjectId"],
                    a["operation"],
                    a["actor"],
                    a["occurredAt"]
                ])
            })
            .collect();
        let events: Vec<_> = state
            .events
            .iter()
            .map(|e| {
                json!([
                    e["eventId"],
                    e["workerId"],
                    e["submissionHash"],
                    e["timestamp"],
                    e["controllerLeaseVersion"],
                    e["state"],
                    e["resolvedAt"],
                    e.get("resolvedBy").is_some(),
                    e["resolvedBy"]
                ])
            })
            .collect();
        json!({"subjects":subjects,"audits":audits,"events":events,"handoffs":state.handoffs})
    }

    #[test]
    fn activity_mode_keeps_every_projected_field_and_drops_the_rest() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/store/ts/orchestration");
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("orchestration");
        std::fs::create_dir_all(&journal).unwrap();
        std::fs::copy(
            fixture.join("worker-coordination-v1.jsonl"),
            journal.join("worker-coordination-v1.jsonl"),
        )
        .unwrap();
        let store = WorkerCoordinationStore::new(dir.path());
        let full = store.replay_copy().unwrap();
        let slim = store.replay_mode(Mode::Activity).unwrap();
        assert!(!full.audits.is_empty() && !full.events.is_empty() && !full.handoffs.is_empty());
        assert_eq!(projected(&full), projected(&slim));
        assert!(
            slim.receipts.is_empty() && slim.checkpoints.is_empty() && slim.liveness.is_empty()
        );
        assert!(!full.receipts.is_empty());
    }
}
