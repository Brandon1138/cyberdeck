use super::*;
use crate::projection::sessions::Sessions;

fn initial_receipt(ledger: &Value) -> Option<&'static str> {
    if ledger["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|t| t["data"]["turnNumber"] == 1 && t["data"]["outcome"] == "cancelled")
    {
        Some("cancelled")
    } else if ledger["canonicalTurns"].as_u64().unwrap_or_default() > 0 {
        Some("completed")
    } else {
        None
    }
}
struct Initial {
    ledger: Value,
    receipt: Option<&'static str>,
    unavailable: Option<String>,
}
impl SessionRuntimeAssembly {
    async fn initial(&self, r: &SessionRecord) -> Result<Initial> {
        let id = r["id"].as_str().unwrap_or_default();
        let mut initial = Initial {
            ledger: Value::Null,
            receipt: None,
            unavailable: None,
        };
        let Some(port) = &self.turns else {
            return Ok(initial);
        };
        initial.ledger = port.read_completion_ledger(id).await?;
        let Some(instruction) = r["initialInstructionId"].as_str() else {
            return Ok(initial);
        };
        initial.receipt = initial_receipt(&initial.ledger);
        if initial.receipt.is_some() {
            return Ok(initial);
        }
        let input = CaptureWorkerTurns {
            session_id: id.into(),
            provider: r["provider"].as_str().unwrap_or_default().into(),
            cwd: r["cwd"].as_str().unwrap_or_default().into(),
            created_at: r["createdAt"].as_str().unwrap_or_default().into(),
            initial_instruction_id: Some(instruction.into()),
            codex_marker_required: Some(r["codexActorMarker"] == true),
            turn_number: initial.ledger["completedTurns"]
                .as_u64()
                .unwrap_or_default()
                + 1,
            allow_fallback: Some(false),
            ..Default::default()
        };
        let Ok(mut observation) = port.observe_provider_turns(input).await else {
            initial.unavailable = Some(
                "Native first-turn evidence could not be read; resume or restart to retry without resending the brief".into()
            );
            return Ok(initial);
        };
        if r["provider"] == "codex" && observation.native_source_available == Some(false) {
            initial.unavailable = Some(
                "Exact native first-turn identity is unavailable; resume or restart to retry without resending the brief".into()
            );
            return Ok(initial);
        }
        observation
            .turns
            .retain(|t| t.transport == "provider-native");
        if !observation.turns.is_empty() {
            port.commit_provider_turns(observation).await?;
            initial.ledger = port.read_completion_ledger(id).await?;
            initial.receipt = initial_receipt(&initial.ledger);
        }
        Ok(initial)
    }
    pub async fn recover(&self, stored: impl IntoIterator<Item = SessionRecord>) -> Result<()> {
        let mut scouts = vec![];
        for mut record in stored {
            let initial = self.initial(&record).await?;
            let id = record["id"].as_str().unwrap_or_default().to_owned();
            if let Some(message) = &initial.unavailable {
                let data = json!({
                    "instructionId":record["initialInstructionId"], "provider":record["provider"]
                });
                self.registry
                    .transcript(&id, "lifecycle", "broker", message, data)
                    .await?;
            }
            let changed = Sessions::recover_retained(&mut record, &timestamp());
            let session = self.registry.insert(record, initial.receipt.is_none())?;
            let updates = {
                let mut r = session.lock();
                r.recovery_failure = initial.unavailable;
                r.completed_turns = initial.ledger["completedTurns"]
                    .as_u64()
                    .unwrap_or_default();
                r.canonical_turns = initial.ledger["canonicalTurns"]
                    .as_u64()
                    .unwrap_or_default();
                if r.record["profile"] == "scout" {
                    scouts.push(session.clone())
                }
                r.inputs.restore(&id, &initial.ledger)
            };
            self.registry.transitions(updates);
            if changed {
                self.registry.persist(&session).await?
            }
        }
        for session in scouts {
            self.registry
                .effects
                .stage(Stage::RecoverScout, session, 0)
                .await?;
        }
        Ok(())
    }
    pub async fn retry_initial_instruction_recovery(&self, id: &str) -> Result<()> {
        let session = self.registry.session(id)?;
        let record = session.lock().record.clone();
        let initial = self.initial(&record).await?;
        session.lock().recovery_failure = initial.unavailable.clone();
        if let Some(message) = initial.unavailable {
            return Err(RegistryError::new("SESSION_RESUME_UNAVAILABLE", message).for_session(id));
        }
        if let (Some(state), Some(instruction)) =
            (initial.receipt, record["initialInstructionId"].as_str())
        {
            self.registry.transitions(vec![InstructionStateUpdate {
                session_id: id.into(),
                instruction_id: instruction.into(),
                state: state.into(),
                at: timestamp(),
                turn: None,
            }])
        }
        Ok(())
    }
}
