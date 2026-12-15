use super::*;

impl Agents {
    fn all_runs(&self) -> Result<&Rows> {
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
        let run = self.all_runs()?.get(id).ok_or_else(|| {
            RpcError::new("WORKFLOW_NOT_FOUND", format!("Workflow {id} was not found"))
        })?;
        if !array(&run["participantSessionIds"]).contains(&p["actorSessionId"]) {
            return Err(RpcError::new(
                "WORKFLOW_PARTICIPANT_REQUIRED",
                "Actor is not a workflow participant",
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
        let after = num(&p["afterCursor"]);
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
