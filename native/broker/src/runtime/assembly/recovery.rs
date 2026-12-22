use super::*;
use crate::projection::sessions::Sessions;

pub(crate) fn managed_peer(record: &Value) -> bool {
    record["kind"] == "orchestrator"
        && matches!(record["provider"].as_str(), Some("antigravity" | "grok"))
}

pub(crate) fn initial_receipt(record: &Value, ledger: &Value) -> Option<&'static str> {
    if managed_peer(record) {
        // A later native answer cannot consume a missing or scraped launch.
        let first = ledger["turns"]
            .as_array()?
            .iter()
            .find(|t| t["data"]["turnNumber"] == 1)?;
        let d = &first["data"];
        if first["sessionId"] != record["id"]
            || d["provider"] != record["provider"]
            || d["instructionId"] != record["initialInstructionId"]
        {
            return None;
        }
        if d["outcome"] == "cancelled" {
            return Some("cancelled");
        }
        let native = d["nativeSessionId"].as_str()?;
        let activity = d["nativeActivityId"].as_str()?;
        return (d["transport"] == "provider-native"
            && d["generation"] == 1
            && !native.is_empty()
            && activity.starts_with(&format!("{native}:"))
            && d["semanticTurnId"] == format!("{}:{activity}", record["provider"].as_str()?))
        .then_some("completed");
    }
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
        initial.receipt = initial_receipt(r, &initial.ledger);
        if initial.receipt.is_some() {
            return Ok(initial);
        }
        let peer = managed_peer(r);
        if peer
            && initial.ledger["completedTurns"]
                .as_u64()
                .unwrap_or_default()
                > 0
        {
            // The ledger retains only the last 64 answers. Do not re-arm an
            // evicted launch, or assign a different ordinal to the brief.
            if initial.ledger["completedTurns"]
                .as_u64()
                .unwrap_or_default()
                <= 64
            {
                initial.unavailable =
                    Some("The first turn does not identify this launch instruction".into());
            }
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
        if r["provider"] == "codex" && observation.native_source_available == Some(false)
            || peer
                && (observation.session_id != id
                    || r["provider"] != observation.provider
                    || observation.turn_number != 1
                    || observation.native_source_available != Some(true)
                    || observation.turns.len() != 1
                    || !observation.turns.first().is_some_and(|t| {
                        t.transport == "provider-native"
                            && t.data.as_ref().is_some_and(|d| {
                                d["generation"] == 1 && d["instructionId"] == instruction
                            })
                    }))
        {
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
            initial.receipt = initial_receipt(r, &initial.ledger);
        }
        Ok(initial)
    }
    pub async fn recover(&self, stored: impl IntoIterator<Item = SessionRecord>) -> Result<()> {
        self.recover_preserving(stored, None).await
    }
    pub(crate) async fn recover_preserving(
        &self,
        stored: impl IntoIterator<Item = SessionRecord>,
        resident: Option<&str>,
    ) -> Result<()> {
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
            let changed = if resident == Some(&id) {
                // A missing broker handle is expected here. Preserve the exact
                // catalog generation pending a fresh supervisor challenge.
                record["attachmentState"] = "detached".into();
                false
            } else {
                Sessions::recover_retained(&mut record, &timestamp())
            };
            let track = initial.receipt.is_none()
                && (!managed_peer(&record)
                    || initial.ledger["completedTurns"]
                        .as_u64()
                        .unwrap_or_default()
                        == 0);
            let session = self.registry.insert(record, track)?;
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
            if managed_peer(&record) {
                let mut r = session.lock();
                r.completed_turns = initial.ledger["completedTurns"]
                    .as_u64()
                    .unwrap_or_default();
                r.canonical_turns = initial.ledger["canonicalTurns"]
                    .as_u64()
                    .unwrap_or_default();
                r.inputs
                    .rendered
                    .retain(|entry| entry.target.instruction_id != instruction);
            }
            self.registry.transitions(vec![InstructionStateUpdate {
                session_id: id.into(),
                instruction_id: instruction.into(),
                state: state.into(),
                at: timestamp(),
                turn: managed_peer(&record).then_some(1),
            }])
        }
        Ok(())
    }
}
