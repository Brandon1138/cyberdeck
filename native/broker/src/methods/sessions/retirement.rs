//! Startup housekeeping and operator deletion share artifact cleanup, but
//! only operator deletion unlinks family members and emits session.deleted.
mod execution;
use super::{
    Cache, MethodResult, Model, RpcError, Sessions, store_error,
    write::{now, persist, text},
};
use crate::{
    jsjson,
    store::{Journal, Result, SessionStore, StoreError, ThreadTranscriptStore, files},
};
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
        // P2-MERGE(p2-strigoi): supply startup's verified pins, reconciled
        // pending deletions and skip flag before selecting any cleanup.
        let Ok(pins) = Sessions::retention_pins(root) else {
            return Ok(records);
        };
        expired.retain(|id| !protected.contains(id) && !pins.contains(id));
    }
    if expired.is_empty() {
        store.compact_if_needed()?;
        return Ok(records);
    }

    let mut transcript = Transcript::new(root);
    records.retain(|r| {
        if !expired.contains(text(&r["id"])) {
            return true;
        }
        // TS Promise.allSettled: stop on the first failure for this id only.
        let _ = cleanup(r, &mut transcript, None);
        false
    });
    store.compact(&records)?;
    Ok(records)
}

/// SessionRuntimeAssembly.recover writes changed lifecycle observations after
/// retention. The original slice stays unchanged for migration 0001.
pub fn recover_catalog_on_startup(store: &mut SessionStore, retained: &[Value]) -> Result<()> {
    for original in retained {
        let mut row = original.clone();
        if Sessions::recover_retained(&mut row, &now()) {
            store.put(&row)?;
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
fn before_delete(root: &Path, id: &str) -> std::result::Result<(), RpcError> {
    // P2-MERGE(p2-strigoi): replace conservative read-only pins with
    // evidence.beforeDelete(id) including held and durable source relevance.
    match Sessions::retention_pins(root) {
        Ok(pins) if !pins.contains(id) => Ok(()),
        _ => Err(referenced()),
    }
}

pub(super) fn delete(model: &Model, store: &mut SessionStore, record: &Value) -> MethodResult {
    delete_with_runtime(model, store, record, &execution::Unavailable)
}

fn delete_with_runtime(
    model: &Model,
    store: &mut SessionStore,
    record: &Value,
    runtime: &dyn RetirementRuntime,
) -> MethodResult {
    let shared = &model.sessions.shared;
    let root = &shared.ctx.state_dir;
    let id = text(&record["id"]);
    before_delete(root, id)?;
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
    // P2-MERGE(p2-strigoi): withDeletion(id, commit) saves pending under
    // binding authority, then releases it before this callback begins.
    before_delete(root, id)?;
    if record["kind"] == "orchestrator" {
        // P2-MERGE(p2-orch): resetSessionBinding(id), including the reset
        // tombstone and removal observer, before persisting detached children.
        if shared
            .bindings
            .lock()
            .find_by_session_id(id)
            .map_err(store_error)?
            .is_some_and(|binding| binding["kind"] == "resident")
        {
            return Err(referenced());
        }
    }
    let mut detached = HashSet::new();
    for child in record["childIds"].as_array().into_iter().flatten() {
        if !detached.insert(text(child)) {
            continue;
        }
        if let Some(mut r) = model.sessions.record(text(child)).cloned()
            && r["parentSessionId"] == id
        {
            r.as_object_mut()
                .expect("record")
                .shift_remove("parentSessionId");
            persist(model, store, &mut r)?;
        }
    }
    Journal::new(root)
        .append(
            &json!({"id":Uuid::new_v4().to_string(),"type":"session.deleted",
        "sessionId":id,"occurredAt":now(),"data":{"executionState":record["executionState"]}}),
        )
        .map_err(store_error)?;
    let mut transcript = Transcript::new(root);
    {
        let mut cached = shared.transcript.lock();
        transcript.cursor = Some(cached.latest_cursor().map_err(store_error)?);
        transcript
            .append(id, "session deleted", json!({}))
            .map_err(store_error)?;
        *cached = ThreadTranscriptStore::new(root);
    }
    if let Some(parent) = record["parentSessionId"].as_str()
        && let Some(mut r) = model.sessions.record(parent).cloned()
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
        persist(model, store, &mut r)?;
    }
    runtime.retire_turns(id);
    let launch_cleanup = runtime.cleanup_launch(record);
    {
        let mut cached = shared.transcript.lock();
        cleanup(record, &mut transcript, Some(launch_cleanup)).map_err(store_error)?;
        *cached = ThreadTranscriptStore::new(root);
    }
    store.delete(id).map_err(store_error)?;
    shared.invalidate(Cache::Catalog);
    // P2-MERGE(p2-strigoi): return from the deletion callback here. Mark
    // complete under binding authority only after the synced tombstone.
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
        // P2-MERGE(p2-strigoi): continuity.beforeDelete(id) immediately
        // before each binding removal. Continuity failures must propagate.
        let path = root.join(format!("threads/{provider}-conversations/{id}.json"));
        attempt(remove_file(&path).and_then(|_| {
            remove_file(&root.join(format!("containers/native-bindings/{id}.json")))
        }))?;
    }
    // P2-MERGE(p2-strigoi): continuity.beforeDelete(id) before retirement.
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
}
impl<'a> Transcript<'a> {
    fn new(root: &'a Path) -> Self {
        Self { root, cursor: None }
    }
    fn append(&mut self, id: &str, label: &str, data: Value) -> Result<()> {
        let cursor = match self.cursor {
            Some(n) => n,
            None => ThreadTranscriptStore::new(self.root).latest_cursor()?,
        } + 1;
        self.cursor = Some(cursor);
        if cursor > jsjson::MAX_SAFE_INTEGER {
            return Err(StoreError::Invalid("Invalid transcript cursor"));
        }
        let event = json!({"id":Uuid::new_v4().to_string(),"cursor":cursor,"sessionId":id,
            "occurredAt":now(),"kind":"lifecycle","source":"broker","text":label,"data":data});
        // P2-MERGE(p2-orch): serialize transcript writes under binding
        // authority before the local queue, including the cursor selection.
        // P2-MERGE(p2-strigoi): continuity.event(event) before rotation.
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
