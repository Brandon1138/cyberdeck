use super::*;

pub(super) fn target(record: &Value) -> &str {
    rows(&record["continuations"]).last().map_or_else(
        || text(&record["targetSessionId"]),
        |last| text(&last["effectiveTargetSessionId"]),
    )
}
pub(super) fn reached(status: &str) -> bool {
    matches!(status, "submitted" | "acknowledged" | "completed")
}
fn can_cancel(r: &Value) -> bool {
    matches!(text(&r["status"]), "accepted" | "queued")
        && r.get("deliveryAttemptAt").is_none()
        && r["submissionAttempt"]["outcome"] != "unknown"
}

// A broker notice carries no work of its own. The operator can retire one
// whose write is uncertain: cancelling never types it again, and the kept
// submissionAttempt still says that the outcome is unknown.
fn stranded_wake(r: &Value) -> bool {
    matches!(text(&r["status"]), "accepted" | "queued")
        && r["submissionKind"] == "wake"
        && r["brokerOwned"] == true
        && r.get("renderedAt").is_none()
        && r["submissionAttempt"]["outcome"] == "unknown"
}

fn instruction_error(e: store::StoreError) -> RpcError {
    match e {
        store::StoreError::Diagnostic { .. } => store_error(e),
        _ => internal(e),
    }
}

impl Feed {
    // Keep guards inside selectors. Observing an append may synchronously
    // trigger another queue operation or read the very same mailbox.
    pub(super) fn instruction_list(&self, target: Option<&str>) -> Result<Vec<Value>> {
        self.instructions
            .lock()
            .list(target)
            .map_err(instruction_error)
    }
    pub(super) fn instruction(&self, id: &str) -> Result<Option<Value>> {
        self.instructions.lock().get(id).map_err(instruction_error)
    }
    pub(super) fn unsettled(&self) -> Result<Vec<Value>> {
        self.instructions
            .lock()
            .list_unsettled()
            .map_err(instruction_error)
    }
    pub(in crate::methods) fn mailbox(&self, actor: &str) -> Result<Vec<Value>> {
        self.instruction_list(Some(actor))
    }

    pub(super) fn put(&self, row: &Value) -> MethodResult {
        let record = self
            .instructions
            .lock()
            .put(row, &self.evidence)
            .map_err(instruction_error)?;
        let sources = self.sources();
        let worker = sources.model.feed_session(target(&record)).ok();
        self.committed_instruction(&record, worker);
        self.observe_instruction(&record);
        Ok(record)
    }

    pub(super) fn withdraw(&self, p: &Value) -> MethodResult {
        let Some(mut r) = self.instruction(text(&p["instructionId"]))?.filter(|r| {
            r["targetSessionId"] == p["targetSessionId"] || target(r) == p["targetSessionId"]
        }) else {
            return Ok(json!({"outcome":"NOT_FOUND"}));
        };
        if r["targetSessionId"] != p["targetSessionId"] || r["messageId"] != p["messageId"] {
            return Ok(json!({"outcome":"IDENTITY_MISMATCH"}));
        }
        if r["status"] != "cancelled" {
            if !can_cancel(&r) && (!stranded_wake(&r) || self.settling(text(&r["id"]))) {
                return Ok(json!({"outcome":"TOO_LATE","instruction":r}));
            }
            remove(&mut r, &["holdReason"]);
            r["status"] = json!("cancelled");
            r["withdrawal"] = json!({"kind":"operator","reason":p["reason"],"authority":p["authority"],"at":self.now()});
            r["updatedAt"] = json!(self.now());
            r = self.put(&r)?;
        }
        Ok(json!({"outcome":"CANCELLED","instruction":r}))
    }

    /// The agent.instruction.list schema accepts only targetSessionId. The
    /// queue receives acknowledgements through this broker-only observer.
    pub fn instruction_state(&self, update: &Value) -> Result<()> {
        let session = text(&update["sessionId"]);
        let state = text(&update["state"]);
        self.serialized(|| {
            let Some(mut r) = self.instruction(text(&update["instructionId"]))? else {
                return Ok(());
            };
            let old = text(&r["status"]);
            let rank = |status: &str| {
                [
                    "accepted",
                    "queued",
                    "rendered",
                    "submitted",
                    "acknowledged",
                    "completed",
                ]
                .iter()
                .position(|k| *k == status)
            };
            if target(&r) != session
                || (!rows(&r["continuations"]).is_empty() && matches!(old, "accepted" | "queued"))
                || old == state
                || matches!(old, "completed" | "undelivered" | "cancelled")
                || rank(state).is_some_and(|next| rank(old).is_some_and(|i| next < i))
                || update.get("turn").is_some()
                    && r.get("expectedTurn").is_some()
                    && update["turn"] != r["expectedTurn"]
            {
                return Ok(());
            }
            r["status"] = json!(state);
            r["updatedAt"] = update["at"].clone();
            if state == "rendered" || reached(state) {
                remove(&mut r, &["holdReason", "holdDetail"]);
            }
            if state == "rendered" && r.get("renderedAt").is_none() {
                r["renderedAt"] = update["at"].clone();
            }
            if reached(state) {
                remove(&mut r, &["deliveryAttemptAt"]);
                if let Some(turn) = update.get("turn") {
                    r["expectedTurn"] = turn.clone();
                }
                if r.get("submittedAt").is_none() {
                    r["submittedAt"] = update["at"].clone();
                }
            }
            if state == "completed" {
                r["completedAt"] = update["at"].clone();
            }
            self.put(&r)?;
            Ok(())
        })?;
        if reached(state) {
            self.flush_instructions(session)?;
        }
        Ok(())
    }

    pub fn recover_pending_instructions(&self) -> Result<()> {
        let pending = self.unsettled()?;
        let mut sessions = indexmap::IndexMap::<&str, Vec<&Value>>::new();
        for r in &pending {
            if r.get("launch").is_none()
                && r.get("logicalRecipient").is_none()
                && rows(&r["continuations"]).is_empty()
                && r.get("submissionAttempt").is_none()
            {
                sessions
                    .entry(text(&r["targetSessionId"]))
                    .or_default()
                    .push(r);
            }
        }
        for (session, records) in sessions {
            let ledger = self.ledger(session)?;
            for r in records {
                let Some(t) = rows(&ledger["instructionTargets"])
                    .iter()
                    .find(|t| t["instructionId"] == r["id"])
                else {
                    continue;
                };
                if r.get("expectedTurn").is_some() && r["expectedTurn"] != t["expectedTurn"] {
                    continue;
                }
                let Some(receipt) = rows(&ledger["turns"])
                    .iter()
                    .find(|v| v["data"]["turnNumber"] == t["expectedTurn"])
                else {
                    continue;
                };
                self.instruction_state(&json!({"sessionId":session,"instructionId":r["id"],"turn":t["expectedTurn"],
                    "state":if receipt["data"]["outcome"]=="cancelled"{"cancelled"}else{"completed"},"at":self.now()}))?;
            }
            self.flush_instructions(session)?;
        }
        Ok(())
    }

    pub(super) fn withdraw_wake(&self, mut row: Value) -> Result<()> {
        if can_cancel(&row) {
            row["status"] = json!("cancelled");
            row["updatedAt"] = json!(self.now());
            self.put(&row)?;
        }
        Ok(())
    }
}

impl Feed {
    // Durable half of agent.thread.enqueue for Phase 3 and trusted internal
    // callers. No provider-facing RPC is registered by the notification track.
    pub fn enqueue_instruction(&self, input: &Value) -> MethodResult {
        let p = params::parse_writable("agent.thread.enqueue", input)?;
        let id = text(&p["targetSessionId"]);
        let row = self.with_sender(&p, || self.serialized(|| self.accept(&p, None)))?;
        if self.defer(id) {
            return Ok(row);
        }
        self.flush_instructions(id)?;
        Ok(self.instruction(text(&row["id"]))?.unwrap_or(row))
    }

    /// Called by activation before the launch target exists in the catalog.
    pub fn prepare_launch(
        &self,
        actor: &str,
        worker: &Value,
        message: &str,
        id: &str,
        native: bool,
    ) -> MethodResult {
        let p = params::parse_writable(
            "agent.thread.enqueue",
            &json!({
                "actorSessionId":actor,"targetSessionId":worker["id"],"message":message,"messageId":id
            }),
        )?;
        self.admitted(actor, || {
            self.serialized(|| self.accept(&p, Some((worker, native))))
        })
    }

    fn accept(&self, p: &Value, launch: Option<(&Value, bool)>) -> MethodResult {
        let sources = self.sources();
        let model = &sources.model;
        let actor = text(&p["actorSessionId"]);
        let binding = model.feed_binding(actor, true)?.ok_or_else(|| {
            RpcError::new("ACTOR_NOT_AUTHORIZED", "Actor is not a bound orchestrator")
        })?;
        if let Some(sender) = p["senderSessionId"].as_str() {
            model.feed_binding(sender, true)?;
        }
        let worker = match launch {
            Some((worker, _)) => worker,
            None => model.feed_session(text(&p["targetSessionId"]))?,
        };
        if !Agents::feed_allows(&binding, "thread.enqueue", None, &worker["cwd"]) {
            return Err(RpcError::new(
                "CAPABILITY_DENIED",
                "Target thread is outside this orchestrator's enqueue grant",
            ));
        }
        let target = text(&p["targetSessionId"]);
        let existing = self.instruction_list(Some(target))?;
        let mut row = p.clone();
        if row.get("messageId").is_none() {
            row["messageId"] = json!(self.clock.id());
        }
        if let Some(prior) = existing
            .into_iter()
            .find(|i| i["messageId"] == row["messageId"])
        {
            return Ok(prior);
        }
        let at = self.now();
        row["createdAt"] = json!(at);
        row["updatedAt"] = json!(at);
        row["status"] = json!("accepted");
        if let Some((_, native)) = launch {
            row["id"] = row["messageId"].clone();
            row["launch"] = json!(native);
            if native {
                row["expectedTurn"] = json!(1)
            }
        } else {
            row["id"] = json!(self.clock.id());
        }
        self.put(&row)
    }

    /// Only the trusted resident router supplies the actor resolver. A replay
    /// confirms the original snapshot's durability, even after a lost response.
    pub fn accept_resident(
        &self,
        message: &str,
        message_id: &str,
        resolve: impl FnOnce() -> Result<String>,
    ) -> MethodResult {
        self.serialized(|| {
            let message = message.trim_matches(|c: char| c == '\u{feff}' || c.is_whitespace() && c != '\u{85}');
            let prior = self.instruction_list(None)?.into_iter().find(|r| r.get("logicalRecipient").is_some() && r["messageId"] == message_id);
            if let Some(r) = prior {
                if r["message"] != message {
                    return Err(RpcError::new("STRIGOI_MESSAGE_CONFLICT", "Message ID reused"));
                }
                return self.put(&r);
            }
            let actor = resolve()?;
            let at = self.now();
            let row = json!({"id":self.clock.id(),"actorSessionId":actor,"targetSessionId":actor,
                "message":message,"messageId":message_id,"logicalRecipient":{"kind":"resident","key":"resident:strigoi"},
                "status":"accepted","createdAt":at,"updatedAt":at});
            self.put(&row)
        })
    }

    /// Invoke only from broker-owned continuation reconciliation.
    pub fn revise_instruction(
        &self,
        id: &str,
        edit: impl FnOnce(&mut Value) -> Result<bool>,
    ) -> Result<()> {
        self.serialized(|| {
            if let Some(mut row) = self.instruction(id)?
                && edit(&mut row)?
            {
                if row["id"] != id {
                    return Err(internal("INSTRUCTION_ORIGINAL_IMMUTABLE"));
                }
                self.put(&row)?;
            }
            Ok(())
        })
    }
}
