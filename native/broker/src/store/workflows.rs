//! Workflow records have no envelope. Ignore the final fragment on read,
//! but never repair it on append (WorkflowStore uses openPrivateAppendFile).
use super::{
    Result, append_synced, complete_jsonl_lines,
    jobs::{Sources, error, schema},
    replay, string, wire,
};
use crate::jsjson;
use indexmap::{IndexMap, IndexSet};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct WorkflowStore {
    dir: PathBuf,
    sources: Sources,
}
impl WorkflowStore {
    pub fn new(root: &Path, sources: Sources) -> Self {
        Self {
            dir: root.join("orchestration"),
            sources,
        }
    }
    fn read(
        &self,
        file: &str,
        name: &str,
        mut visit: impl FnMut(Value) -> Result<()>,
    ) -> Result<()> {
        complete_jsonl_lines(&self.dir.join(file), |line, _| {
            if wire::trim(line).is_empty() {
                return Ok(());
            }
            let raw = jsjson::document(line)
                .map_err(|e| error("INTERNAL_ERROR", replay::syntax(line, &e)))?;
            visit(schema::parse(name, &raw)?)
        })?;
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
    pub fn messages(&self, id: &str) -> Result<Vec<Value>> {
        let mut messages = vec![];
        self.read("workflow-messages.jsonl", "message", |row| {
            if row["runId"] == id {
                messages.push(row)
            }
            Ok(())
        })?;
        Ok(messages)
    }
    pub fn put_run(&self, run: &Value) -> Result<()> {
        let parsed = schema::parse("run", run)?;
        // P2-MERGE(p2-strigoi): guard [ownerSessionId, ...participantSessionIds] through append and capture.
        append_synced(&self.dir.join("workflow-runs.jsonl"), &parsed)?;
        // P2-MERGE(p2-strigoi): capture parsed workflow run in sources after file fsync, before guard release.
        Ok(())
    }
    pub fn put_message(&self, message: &Value) -> Result<()> {
        let parsed = schema::parse("message", message)?;
        // P2-MERGE(p2-strigoi): guard [fromSessionId, toSessionId] through append and capture.
        append_synced(&self.dir.join("workflow-messages.jsonl"), &parsed)?;
        // P2-MERGE(p2-strigoi): capture parsed message after file fsync, before guard release.
        Ok(())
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
