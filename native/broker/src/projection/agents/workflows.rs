use super::*;
use std::borrow::Cow;
use store::workflows::WorkflowStore;

impl Agents {
    pub(crate) fn workflow_admission(&self, actor: &str) -> Result<()> {
        self.admitted(actor, true).map(|_| ())
    }
    pub(crate) fn workflow_target(&self, binding: &Value, id: &str, owner: bool) -> Result<bool> {
        let target = self.session(id)?;
        Ok(owner
            || actors::allows(
                binding,
                "workflow.run",
                target["sessionId"].as_str(),
                target["cwd"].as_str(),
            ))
    }
    fn all_runs(&self) -> Result<Cow<'_, Rows>> {
        if self.live_control().is_some() {
            return WorkflowStore::new(self.root(), Default::default())
                .runs()
                .map(Cow::Owned)
                .map_err(store_error);
        }
        cached(&self.runs, || {
            let mut runs = Rows::new();
            records::replay(
                &self.root().join("orchestration/workflow-runs.jsonl"),
                "run",
                |row, _| {
                    runs.insert(text(&row["id"]).to_owned(), row);
                    Ok(())
                },
            )?;
            Ok(runs)
        })
        .map(Cow::Borrowed)
    }
    pub(crate) fn runs(&self, _: &Value) -> MethodResult {
        Ok(Value::Array(self.all_runs()?.values().cloned().collect()))
    }
    pub(crate) fn participant_runs(&self, p: &Value) -> MethodResult {
        Ok(Value::Array(
            self.all_runs()?
                .values()
                .filter(|r| array(&r["participantSessionIds"]).contains(&p["actorSessionId"]))
                .cloned()
                .collect(),
        ))
    }
    pub(crate) fn changes(&self, p: &Value) -> MethodResult {
        let id = text(&p["runId"]);
        let runs = self.all_runs()?;
        let run = runs.get(id).ok_or_else(|| {
            RpcError::new("WORKFLOW_NOT_FOUND", format!("Workflow {id} was not found"))
        })?;
        if !array(&run["participantSessionIds"]).contains(&p["actorSessionId"]) {
            return Err(RpcError::new(
                "WORKFLOW_PARTICIPANT_REQUIRED",
                "Actor is not a workflow participant",
            ));
        }
        let after = num(&p["afterCursor"]);
        if self.live_control().is_some() {
            let messages = WorkflowStore::new(self.root(), Default::default())
                .messages(id)
                .map_err(store_error)?;
            return Ok(Value::Array(
                messages
                    .into_iter()
                    .filter(|m| num(&m["cursor"]) > after)
                    .collect(),
            ));
        }
        let messages = cached(&self.messages, || {
            let mut by_run = HashMap::<String, Vec<Value>>::new();
            records::replay(
                &self.root().join("orchestration/workflow-messages.jsonl"),
                "message",
                |row, _| {
                    by_run
                        .entry(text(&row["runId"]).to_owned())
                        .or_default()
                        .push(row);
                    Ok(())
                },
            )?;
            Ok(by_run)
        })?;
        Ok(Value::Array(
            messages
                .get(id)
                .into_iter()
                .flatten()
                .filter(|m| num(&m["cursor"]) > after)
                .cloned()
                .collect(),
        ))
    }
}
