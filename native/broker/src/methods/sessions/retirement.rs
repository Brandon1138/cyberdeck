//! Startup housekeeping and operator deletion share artifact cleanup, but
//! only operator deletion unlinks family members and emits session.deleted.
mod execution;
#[cfg(test)]
mod tests;
use super::{
    Cache, MethodResult, Model, RpcError, Sessions, store_error,
    write::{now, persist, text},
};
use crate::{
    jsjson,
    store::{
        Journal, Result, SessionStore, StoreError, ThreadTranscriptStore, files,
        strigoi::StrigoiStore,
    },
};
pub(super) use execution::ExecutionWriter;
use execution::RetirementRuntime;
use serde_json::{Value, json};
use std::{collections::HashSet, fs, io::Write, path::Path};
use uuid::Uuid;

/// Run under the broker lock after evidence.startup, before constructing Shared.
/// Supply its protected ids and hold flag. Returns the original retained rows
/// for migration, before any interrupted-generation recovery.
pub fn compact_catalog_on_startup(
    store: &mut SessionStore,
    policy: &Value,
    now_ms: i64,
    protected: &HashSet<String>,
    skip_destructive_retention: bool,
) -> Result<Vec<Value>> {
    let mut records = store.load()?;
    if skip_destructive_retention {
        return Ok(records);
    }
    let root = store.state_dir();
    let mut expired = Sessions::retention_candidates(&records, policy, now_ms)?;
    if !expired.is_empty() {
        let Ok(pins) = Sessions::retention_pins(root) else {
            return Ok(records);
        };
        expired.retain(|id| !protected.contains(id) && !pins.contains(id));
    }
    if expired.is_empty() {
        store.compact_if_needed()?;
        return Ok(records);
    }

    let evidence = StrigoiStore::new(root);
    let mut transcript = Transcript::new(root, &evidence);
    records.retain(|r| {
        if !expired.contains(text(&r["id"])) {
            return true;
        }
        // TS Promise.allSettled: stop on the first failure for this id only.
        let _ = evidence.deletion_authority(|| cleanup(r, &mut transcript, None));
        false
    });
    store.compact(&records)?;
    Ok(records)
}

/// SessionRuntimeAssembly.recover writes changed lifecycle observations after
/// retention. The original slice stays unchanged for migration 0001.
pub fn recover_catalog_on_startup(store: &mut SessionStore, retained: &[Value]) -> Result<()> {
    let mut scouts = Vec::new();
    for original in retained {
        let mut row = original.clone();
        if Sessions::recover_retained(&mut row, &now()) {
            store.put(&row)?;
        }
        if row["scout"].is_object() {
            scouts.push(row);
        }
    }
    for mut scout in scouts {
        if Sessions::recover_scout(store.state_dir(), &mut scout, &now()) {
            store.put(&scout)?;
        }
    }
    Ok(())
}

fn referenced() -> RpcError {
    RpcError::new(
        "STRIGOI_EVIDENCE_REFERENCED",
        "STRIGOI_EVIDENCE_REFERENCED: this thread is retained for resident continuity; use strigoi suspend or disable without deleting history",
    )
}
pub(crate) fn controller_id(binding: &Value) -> String {
    text(&crate::projection::coordination_authority::controller(binding)["controllerId"]).to_owned()
}

pub(super) fn before_delete(evidence: &StrigoiStore, id: &str) -> Result<()> {
    // A held shard may itself be unreadable. Check the fence first.
    let controller = if evidence.held() {
        None
    } else {
        evidence.read()?.get("activeBinding").map(controller_id)
    };
    evidence.before_delete(id, controller.as_deref())
}

pub(super) fn deletion_error(e: StoreError) -> RpcError {
    if e.to_string().starts_with("STRIGOI_EVIDENCE_REFERENCED") {
        referenced()
    } else {
        store_error(e)
    }
}

pub(super) fn delete(model: &Model, store: &mut SessionStore, record: &Value) -> MethodResult {
    delete_with_runtime(model, store, record, &execution::Unavailable)
}

pub(super) fn commit_live_delete(
    model: &Model,
    store: &mut SessionStore,
    record: &Value,
    executed: bool,
    cleanup: Option<String>,
) -> MethodResult {
    struct Prepared(Option<String>);
    impl RetirementRuntime for Prepared {
        fn retire(&self, _: &Value) -> std::result::Result<(), RpcError> {
            Ok(())
        }
        fn cleanup_launch(&self, _: &Value) -> Result<()> {
            if let Some(message) = &self.0 {
                return Err(std::io::Error::other(message.clone()).into());
            }
            Ok(())
        }
    }
    let id = text(&record["id"]);
    let evidence = &model.writers.as_ref().expect("writable").evidence;
    if !executed {
        execution::retire(model, id, &execution::Unavailable)?
    }
    evidence.with_deletion_result(
        id,
        || before_delete(evidence, id),
        || delete_retired(model, store, record, &Prepared(cleanup)),
        deletion_error,
    )
}

fn delete_with_runtime(
    model: &Model,
    store: &mut SessionStore,
    record: &Value,
    runtime: &dyn RetirementRuntime,
) -> MethodResult {
    let id = text(&record["id"]);
    let writers = model.writers.as_ref().expect("writable");
    let evidence = &writers.evidence;
    evidence
        .deletion_authority(|| before_delete(evidence, id))
        .map_err(deletion_error)?;
    if matches!(text(&record["executionState"]), "active" | "starting")
        || record["exitCode"].is_null()
    {
        return Err(RpcError::new(
            "SESSION_STILL_ACTIVE",
            "Stop the agent before deleting its thread",
        ));
    }
    execution::retire(model, id, runtime)?;
    runtime.drain_launch(id)?;
    evidence.with_deletion_result(
        id,
        || before_delete(evidence, id),
        || delete_retired(model, store, record, runtime),
        deletion_error,
    )
}

fn delete_retired(
    model: &Model,
    store: &mut SessionStore,
    record: &Value,
    runtime: &dyn RetirementRuntime,
) -> MethodResult {
    let id = text(&record["id"]);
    let writers = model.writers.as_ref().expect("writable");
    let evidence = &writers.evidence;
    evidence
        .deletion_authority(|| before_delete(evidence, id))
        .map_err(deletion_error)?;
    let shared = &model.sessions.shared;
    let root = &shared.ctx.state_dir;
    if record["kind"] == "orchestrator" {
        let manager = crate::methods::orchestrators::Orchestrators::from_shared(
            shared.clone(),
            model.sessions.clone(),
        );
        manager
            .reset_session_binding_observed(id, |binding| {
                if let Some(feed) = &writers.feed {
                    feed.binding_changed(binding, true)?;
                } else {
                    crate::methods::notify::Feed::open(root).binding_changed(binding, true)?;
                }
                crate::methods::leases::lifecycle::binding_removed(shared.clone(), binding)?;
                Ok(())
            })
            .map_err(|e| {
                if e.message.starts_with("STRIGOI_EVIDENCE_REFERENCED") {
                    referenced()
                } else {
                    e
                }
            })?;
    }
    let mut detached = HashSet::new();
    for child in record["childIds"].as_array().into_iter().flatten() {
        if !detached.insert(text(child)) {
            continue;
        }
        if let Some(mut r) = model
            .sessions
            .record_arc(text(child))
            .map_err(store_error)?
            .map(|v| (*v).clone())
            && r["parentSessionId"] == id
        {
            r.as_object_mut()
                .expect("record")
                .shift_remove("parentSessionId");
            persist(model, store, &mut r, Some(id))?;
        }
    }
    Journal::new(root)
        .append(
            &json!({"id":Uuid::new_v4().to_string(),"type":"session.deleted",
        "sessionId":id,"occurredAt":now(),"data":{"executionState":record["executionState"]}}),
        )
        .map_err(store_error)?;
    let mut transcript = Transcript::new(root, evidence);
    evidence
        .deletion_authority(|| {
            let mut cached = shared.transcript.lock();
            jsjson::discard(cached.read_completion_ledger(id)?);
            transcript.cursor = Some(cached.latest_cursor()?);
            transcript.append(id, "session deleted", json!({}))?;
            *cached = ThreadTranscriptStore::writable(root);
            Ok(())
        })
        .map_err(deletion_error)?;
    if let Some(parent) = record["parentSessionId"].as_str()
        && let Some(mut r) = model
            .sessions
            .record_arc(parent)
            .map_err(store_error)?
            .map(|v| (*v).clone())
    {
        if detached.contains(parent) && r["parentSessionId"] == id {
            r.as_object_mut()
                .expect("record")
                .shift_remove("parentSessionId");
        }
        r["childIds"]
            .as_array_mut()
            .expect("childIds")
            .retain(|v| v != id);
        persist(model, store, &mut r, Some(id))?;
    }
    runtime.retire_turns(id);
    let launch_cleanup = runtime.cleanup_launch(record);
    evidence
        .deletion_authority(|| {
            let mut cached = shared.transcript.lock();
            transcript.cursor = Some(cached.latest_cursor()?);
            let result = cleanup(record, &mut transcript, Some(launch_cleanup));
            *cached = ThreadTranscriptStore::writable(root);
            result
        })
        .map_err(deletion_error)?;
    store.delete(id).map_err(store_error)?;
    shared.committed_record(id, None);
    Ok(json!({"deleted":true}))
}

fn remove_file(path: &Path) -> Result<()> {
    files::optional(fs::remove_file(path))?;
    Ok(())
}

fn cleanup(
    record: &Value,
    transcript: &mut Transcript,
    launch_cleanup: Option<Result<()>>,
) -> Result<()> {
    let startup = launch_cleanup.is_none();
    let root = transcript.root;
    let id = text(&record["id"]);
    let mut failures = Vec::new();
    let mut attempt = |result: Result<()>| -> Result<()> {
        if let Err(e) = result {
            if startup || e.to_string().starts_with("STRIGOI_EVIDENCE_") {
                return Err(e);
            }
            failures.push(e.to_string());
        }
        Ok(())
    };
    if let Some(result) = launch_cleanup {
        attempt(result)?;
    }
    if record["profile"] == "scout" {
        let path = root.join("scouts").join(id);
        let result = files::optional(fs::symlink_metadata(&path)).and_then(|meta| match meta {
            Some(m) if m.is_dir() => fs::remove_dir_all(&path),
            Some(_) => fs::remove_file(&path),
            None => Ok(()),
        });
        attempt(result.map_err(StoreError::from))?;
    }
    for provider in ["claude", "codex"] {
        before_delete(transcript.evidence, id)?;
        let path = root.join(format!("threads/{provider}-conversations/{id}.json"));
        attempt(remove_file(&path).and_then(|_| {
            remove_file(&root.join(format!("containers/native-bindings/{id}.json")))
        }))?;
    }
    before_delete(transcript.evidence, id)?;
    attempt(
        transcript
            .append(id, "turn ledger retired", json!({"turnLedgerRetired":true}))
            .and_then(|_| files::sync_private_file(&root.join("threads/semantic-transcript.jsonl")))
            .and_then(|_| remove_file(&root.join(format!("threads/turn-ledgers/{id}.json")))),
    )?;
    for message in failures {
        let _ = transcript.append(
            id,
            "provider launch artifact cleanup failed",
            json!({"reason":"session-deleted","message":message}),
        );
    }
    Ok(())
}

/// Only lifecycle events are written here. Unlike catalog and preference
/// journals, ordinary transcript events deliberately have no fsync.
struct Transcript<'a> {
    root: &'a Path,
    cursor: Option<u64>,
    evidence: &'a StrigoiStore,
}
impl<'a> Transcript<'a> {
    fn new(root: &'a Path, evidence: &'a StrigoiStore) -> Self {
        Self {
            root,
            cursor: None,
            evidence,
        }
    }
    fn append(&mut self, id: &str, label: &str, data: Value) -> Result<()> {
        let cursor = match self.cursor {
            Some(n) => n,
            None => ThreadTranscriptStore::writable(self.root).latest_cursor()?,
        } + 1;
        self.cursor = Some(cursor);
        if cursor > jsjson::MAX_SAFE_INTEGER {
            return Err(StoreError::Invalid("Invalid transcript cursor"));
        }
        let event = json!({"id":Uuid::new_v4().to_string(),"cursor":cursor,"sessionId":id,
            "occurredAt":now(),"kind":"lifecycle","source":"broker","text":label,"data":data});
        let controller = self
            .evidence
            .read()?
            .get("activeBinding")
            .map(controller_id);
        self.evidence.record_event(&event, controller.as_deref())?;
        let mut body = jsjson::stringify(&event)?;
        body.push('\n');
        let dir = self.root.join("threads");
        let path = dir.join("semantic-transcript.jsonl");
        const MAX: u64 = 16 * 1024 * 1024;
        if body.len() as u64 > MAX {
            return Err(StoreError::Invalid(
                "Semantic transcript event exceeds 16777216 byte segment limit",
            ));
        }
        if files::optional(path.metadata())?.is_some_and(|m| m.len() + body.len() as u64 > MAX) {
            let segment = |i| dir.join(format!("semantic-transcript.{i}.jsonl"));
            remove_file(&segment(3))?;
            for i in [2, 1] {
                files::optional(fs::rename(segment(i), segment(i + 1)))?;
            }
            fs::rename(&path, segment(1))?;
        }
        let mut file = files::open_private_append_file(&path)?;
        file.write_all(body.as_bytes())?;
        files::close(file)
    }
}
