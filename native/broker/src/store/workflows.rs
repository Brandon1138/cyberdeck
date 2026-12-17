//! Workflow records have no envelope. Ignore the final fragment on read,
//! but never repair it on append (WorkflowStore uses openPrivateAppendFile).
use super::strigoi::StrigoiStore;
use super::{
    Result, StoreError, files,
    jobs::{Sources, error, schema},
    lines, replay, string, wire,
};
use crate::jsjson;
use indexmap::{IndexMap, IndexSet};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::{fs::File, io::Write};

pub struct WorkflowStore {
    dir: PathBuf,
    sources: Sources,
    evidence: OnceLock<Arc<StrigoiStore>>,
}
impl WorkflowStore {
    pub fn new(root: &Path, sources: Sources) -> Self {
        Self {
            dir: root.join("orchestration"),
            sources,
            evidence: Default::default(),
        }
    }
    fn read(
        &self,
        file: &str,
        name: &str,
        mut visit: impl FnMut(Value) -> Result<()>,
    ) -> Result<()> {
        let path = self.dir.join(file);
        let handle = files::optional(File::open(&path))
            .map_err(|e| node_error(e.into(), "open", Some(&path)))?;
        lines::visit_committed(handle.as_ref(), |line, _| {
            if wire::trim(line).is_empty() {
                return Ok(());
            }
            let raw = jsjson::document(line)
                .map_err(|e| error("INTERNAL_ERROR", replay::syntax(line, &e)))?;
            visit(schema::parse(name, &raw)?)
        })
        .map_err(|e| node_error(e, "read", None))?;
        Ok(())
    }
    pub fn runs(&self) -> Result<IndexMap<String, Value>> {
        let mut runs = IndexMap::new();
        self.read("workflow-runs.jsonl", "run", |row| {
            runs.insert(string(&row, "id")?.to_owned(), row);
            Ok(())
        })?;
        Ok(runs)
    }
    pub(crate) fn visit_messages(&self, visit: impl FnMut(Value) -> Result<()>) -> Result<()> {
        self.read("workflow-messages.jsonl", "message", visit)
    }
    pub fn messages(&self, id: &str) -> Result<Vec<Value>> {
        let mut messages = vec![];
        self.visit_messages(|row| {
            if row["runId"] == id {
                messages.push(row)
            }
            Ok(())
        })?;
        Ok(messages)
    }
    pub fn put_run(&self, run: &Value) -> Result<()> {
        let parsed = schema::parse("run", run)?;
        let ids = std::iter::once(&parsed["ownerSessionId"])
            .chain(super::list(&parsed, "participantSessionIds"))
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        self.publish("workflow-runs.jsonl", &parsed, &ids)
    }
    pub fn put_message(&self, message: &Value) -> Result<()> {
        let parsed = schema::parse("message", message)?;
        let ids = [
            string(&parsed, "fromSessionId")?.to_owned(),
            string(&parsed, "toSessionId")?.to_owned(),
        ];
        self.publish("workflow-messages.jsonl", &parsed, &ids)
    }
    pub(crate) fn with_evidence(self, evidence: Arc<StrigoiStore>) -> Self {
        let _ = self.evidence.set(evidence);
        self
    }
    fn publish(&self, file: &str, parsed: &Value, ids: &[String]) -> Result<()> {
        let evidence = self
            .evidence
            .get_or_init(|| Arc::new(StrigoiStore::new(self.dir.parent().expect("workflow root"))));
        evidence.publishing(ids, |controller| {
            append_synced(&self.dir.join(file), parsed)?;
            evidence.record("workflow", string(parsed, "id")?, parsed, ids, controller)
        })
    }
    /// Input has passed CreateWorkflowParamsSchema. Check the actor as a
    /// session too, but only other participants require workflow.run.
    pub fn participants(p: &Value) -> Result<Vec<&str>> {
        let actor = string(p, "actorSessionId")?;
        let mut participants = IndexSet::new();
        participants.insert(actor);
        for id in super::list(p, "participantSessionIds") {
            participants.insert(id.as_str().ok_or_else(super::corrupt)?);
        }
        Ok(participants.into_iter().collect())
    }
    pub fn create(&self, p: &Value, participants: &[&str]) -> Result<Value> {
        let actor = string(p, "actorSessionId")?;
        let at = self.sources.now();
        let run = schema::parse(
            "run",
            &json!({"id":self.sources.id(),"ownerSessionId":actor,"name":p["name"],
            "participantSessionIds":participants,"status":"active","limits":p.get("limits").cloned().unwrap_or_else(||json!({})),
            "messageCount":0,"turnCount":0,"createdAt":at,"updatedAt":at}),
        )?;
        self.put_run(&run)?;
        Ok(run)
    }
    pub fn cancel(&self, id: &str, actor: Option<&str>, reason: &str) -> Result<Value> {
        let mut run = self
            .runs()?
            .shift_remove(id)
            .ok_or_else(|| error("WORKFLOW_NOT_FOUND", format!("Workflow {id} was not found")))?;
        if actor.is_some_and(|id| run["ownerSessionId"] != id) {
            return Err(error(
                "WORKFLOW_OWNER_REQUIRED",
                "Only the owner orchestrator or human operator can cancel a workflow",
            ));
        }
        // TS checks ownership only, even when the previous status was completed.
        run["status"] = "cancelled".into();
        run["updatedAt"] = self.sources.now().into();
        run["cancelledReason"] = reason.into();
        self.put_run(&run)?;
        Ok(run)
    }
}

// Keep the syscall name until RPC mapping. Node includes the path for open
// failures but omits it for operations on an already-open descriptor.
fn append_synced(path: &Path, row: &Value) -> Result<()> {
    let bytes = wire::line(row)?;
    let mut file = files::open_private_append_file(path).map_err(|e| {
        if let StoreError::Io(io) = &e
            && io.kind() == std::io::ErrorKind::AlreadyExists
        {
            node_error(e, "mkdir", path.parent())
        } else {
            node_error(e, "open", Some(path))
        }
    })?;
    let result = file
        .write_all(&bytes)
        .map_err(|e| node_error(e.into(), "write", None))
        .and_then(|_| {
            file.sync_all()
                .map_err(|e| node_error(e.into(), "fsync", None))
        });
    files::close(file).map_err(|e| node_error(e, "close", None))?;
    result
}
fn node_error(err: StoreError, operation: &str, path: Option<&Path>) -> StoreError {
    let StoreError::Io(io) = &err else { return err };
    let (code, detail) = match io.raw_os_error() {
        Some(libc::EISDIR) => ("EISDIR", "illegal operation on a directory"),
        Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
        Some(libc::EEXIST) => ("EEXIST", "file already exists"),
        Some(libc::ENOENT) => ("ENOENT", "no such file or directory"),
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::EPERM) => ("EPERM", "operation not permitted"),
        Some(libc::EROFS) => ("EROFS", "read-only file system"),
        Some(libc::ENOSPC) => ("ENOSPC", "no space left on device"),
        Some(libc::EIO) => ("EIO", "i/o error"),
        Some(libc::EINVAL) => ("EINVAL", "invalid argument"),
        Some(libc::ELOOP) => ("ELOOP", "too many symbolic links encountered"),
        Some(libc::EMFILE) => ("EMFILE", "too many open files"),
        Some(libc::ENFILE) => ("ENFILE", "file table overflow"),
        Some(libc::ENAMETOOLONG) => ("ENAMETOOLONG", "name too long"),
        Some(libc::EFBIG) => ("EFBIG", "file too large"),
        Some(libc::EBADF) => ("EBADF", "bad file descriptor"),
        Some(libc::ENOMEM) => ("ENOMEM", "not enough memory"),
        Some(libc::EINTR) => ("EINTR", "interrupted system call"),
        Some(libc::EAGAIN) => ("EAGAIN", "resource temporarily unavailable"),
        Some(libc::EBUSY) => ("EBUSY", "resource busy or locked"),
        Some(libc::ENODEV) => ("ENODEV", "no such device"),
        Some(libc::ENXIO) => ("ENXIO", "no such device or address"),
        Some(libc::ENOSYS) => ("ENOSYS", "function not implemented"),
        Some(libc::ENOTSUP) => ("ENOTSUP", "operation not supported on socket"),
        Some(libc::EOVERFLOW) => ("EOVERFLOW", "value too large for defined data type"),
        Some(libc::EPIPE) => ("EPIPE", "broken pipe"),
        Some(libc::ETIMEDOUT) => ("ETIMEDOUT", "connection timed out"),
        Some(libc::ETXTBSY) => ("ETXTBSY", "text file is busy"),
        _ => return err,
    };
    let suffix = path
        .map(|p| format!(" '{}'", p.display()))
        .unwrap_or_default();
    error(code, format!("{code}: {detail}, {operation}{suffix}"))
}
