//! Phase 3 supplies the executor backend. No host/container operations here.
use super::{Model, RpcError, Value, files, jsjson, now, store_error};
use crate::store::complete_jsonl_lines;
use serde_json::json;
use std::io::Write;

#[derive(Default)]
pub(in crate::methods::sessions) struct ExecutionWriter {
    uncertain: parking_lot::Mutex<bool>,
}

impl ExecutionWriter {
    fn append(
        &self,
        path: &std::path::Path,
        failure: &Value,
        sync: impl FnOnce(std::fs::File) -> crate::store::Result<()>,
    ) -> crate::store::Result<()> {
        let mut uncertain = self.uncertain.lock();
        if *uncertain {
            return Err(crate::store::StoreError::Invalid(
                "EXECUTION_STORE_UNCERTAIN",
            ));
        }
        let mut body = jsjson::stringify(failure)?;
        body.push('\n');
        let mut handle = files::open_private_append_file(path)?;
        // Opening can fail cleanly. After the first write we cannot know how
        // much of a row survived, even if a full LF is visible on the next read.
        *uncertain = true;
        handle.write_all(body.as_bytes())?;
        sync(handle)?;
        *uncertain = false;
        Ok(())
    }
}

pub(super) trait RetirementRuntime {
    // Recovered sessions have neither a process nor a provider launch.
    fn drain_launch(&self, _id: &str) -> Result<(), RpcError> {
        Ok(())
    }
    fn retire_turns(&self, _id: &str) {}
    fn cleanup_launch(&self, _record: &Value) -> crate::store::Result<()> {
        Ok(())
    }
    fn sync_execution(&self, file: std::fs::File) -> crate::store::Result<()> {
        files::sync_and_close(file)
    }
    fn retire(&self, execution: &Value) -> Result<(), RpcError>;
}
pub(super) struct Unavailable;
impl RetirementRuntime for Unavailable {
    fn retire(&self, _: &Value) -> Result<(), RpcError> {
        Err(RpcError::new(
            "EXECUTOR_UNAVAILABLE",
            "EXECUTOR_UNAVAILABLE",
        ))
    }
}

// WorkerExecutionService.retire looks up the durable execution by session
// id. A launch preference alone does not establish a container to destroy.
pub(super) fn retire(
    model: &Model,
    id: &str,
    backend: &dyn RetirementRuntime,
) -> Result<(), RpcError> {
    let root = &model.sessions.shared.ctx.state_dir;
    let path = root.join("worker-executions.jsonl");
    if !path.try_exists().map_err(|e| store_error(e.into()))? {
        return Ok(());
    }
    // Phase 1 performs the execution schema and identity validation.
    model.sessions.execution_health().map_err(store_error)?;
    let mut current = None;
    let boundary = complete_jsonl_lines(&path, |line, _| {
        if line.is_empty() {
            return Ok(());
        }
        let row = jsjson::document(line)?;
        if row["ref"]["sessionId"] == id {
            current = Some(row)
        }
        Ok(())
    })
    .map_err(store_error)?;
    let Some(record) = current else { return Ok(()) };
    if record["ref"]["executor"] == "host" || record["phase"] == "destroyed" {
        return Ok(());
    }
    backend.retire(&record).inspect_err(|_| {
        // P2-MERGE(p2-startup): WorkerExecutionStore.open must save and sync
        // execution-torn-tail evidence before truncation, before serving RPCs.
        // Never splice a best-effort failure record onto unresolved evidence.
        if boundary.tail_bytes != 0 {
            return;
        }
        // A missing backend also takes TS's best-effort recovery-failed path.
        let mut failure = json!({"schemaVersion":1,
            "ref":ordered(&record["ref"],&["brokerId","executionId","workerId","sessionId","generation","executor","workspaceId","backendId"]),
            "request":ordered(&record["request"],&["executor","profile"]),
            "phase":"failed","updatedAt":now(),"failure":"recovery","cleanupFailed":true});
        for key in ["cleanupEligibleAt","attemptDeadline","renewedLeaseExpiresAt","guestOutcome","manifestRef"] {
            if let Some(value) = record.get(key) {
                failure[key] = if key=="guestOutcome"{ordered(value,&["exitCode","oomKilled"])}else{value.clone()}
            }
        }
        let writer = &model.writers.as_ref().expect("writable").execution;
        if writer.append(&path, &failure, |file| backend.sync_execution(file)).is_ok() {
            model.sessions.shared.invalidate(super::Cache::Catalog);
        }
    })
}

// WorkerExecutionStore.put re-parses the object, stripping unknown fields
// and serializing even a historical input in schema order.
fn ordered(row: &Value, keys: &[&str]) -> Value {
    let mut result = json!({});
    for &key in keys {
        if let Some(value) = row.get(key) {
            result[key] = value.clone()
        }
    }
    result
}

#[test]
fn failed_execution_sync_fences_second_delete_until_reopen() {
    use crate::{
        projection::{context::ReadContext, sessions::Sessions},
        store::SessionStore,
    };
    use std::{fs, sync::Arc};
    struct SyncFailure;
    impl RetirementRuntime for SyncFailure {
        fn retire(&self, execution: &Value) -> Result<(), RpcError> {
            Unavailable.retire(execution)
        }
        fn sync_execution(&self, _: fs::File) -> crate::store::Result<()> {
            Err(std::io::Error::from_raw_os_error(libc::EIO).into())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let seed = jsjson::parse(include_str!(
        "../../../../tests/oracles/p2-fleet/container.json"
    ))
    .unwrap();
    for entry in seed["before"].as_array().unwrap() {
        let path = root.join(entry["path"].as_str().unwrap());
        if let Some(body) = entry["body"].as_str() {
            fs::write(path, body).unwrap();
        } else {
            fs::create_dir(path).unwrap();
        }
    }
    let mut store = SessionStore::new(root);
    let row = store.load().unwrap().remove(0);
    let open = || {
        Model::writable(Arc::new(
            Sessions::open(Arc::new(ReadContext {
                state_dir: root.to_owned(),
            }))
            .unwrap(),
        ))
    };
    let model = open();
    let bytes = || fs::read(root.join("worker-executions.jsonl")).unwrap();
    let original = bytes();
    let mut delete = |m: &Model, backend: &dyn RetirementRuntime| {
        assert_eq!(
            super::delete_with_runtime(m, &mut store, &row, backend)
                .unwrap_err()
                .code,
            "EXECUTOR_UNAVAILABLE"
        );
    };
    delete(&model, &SyncFailure);
    let uncertain = bytes();
    assert!(uncertain.len() > original.len() && uncertain.ends_with(b"\n"));
    delete(&model, &Unavailable);
    assert_eq!(bytes(), uncertain);
    drop(model);
    delete(&open(), &Unavailable);
    assert!(bytes().len() > uncertain.len());
}
