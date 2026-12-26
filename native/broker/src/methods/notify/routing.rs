//! Resident addresses are projected from the existing instruction journal.
//! No second mailbox and no automatic retry after an uncertain submission.
use super::{instructions::target, *};
use indexmap::IndexSet;

fn failure(code: &str) -> RpcError {
    RpcError::new(code, code)
}

fn safe(r: &Value) -> bool {
    matches!(text(&r["status"]), "accepted" | "queued")
        && r.get("renderedAt").is_none()
        && r["launch"] != true
        && r.get("deliveryAttemptAt").is_none()
        && r["submissionAttempt"]["outcome"] != "unknown"
}

pub(super) fn effective(r: &Value) -> Value {
    let mut next = r.clone();
    if let Some(last) = rows(&r["continuations"]).last() {
        next["actorSessionId"] = last["effectiveActorSessionId"].clone();
        next["targetSessionId"] = last["effectiveTargetSessionId"].clone();
        remove(&mut next, &["senderSessionId"]);
        if let Some(id) = last.get("effectiveSenderSessionId") {
            next["senderSessionId"] = id.clone();
        }
    }
    next
}

fn resolve(r: &Value, state: &Value, pins: &IndexSet<String>) -> MethodResult {
    let active = &state["activeBinding"]["sessionId"];
    if r.get("workflowRunId").is_some()
        && ["actorSessionId", "targetSessionId", "senderSessionId"]
            .iter()
            .any(|k| pins.contains(text(&r[k])) && r[k] != *active)
    {
        return Err(failure("STRIGOI_WORKFLOW_CONTINUATION_REQUIRED"));
    }
    let logical = r.get("logicalRecipient").is_some();
    if !logical && pins.contains(text(&r["targetSessionId"])) && r["targetSessionId"] != *active {
        return Err(failure("STRIGOI_STALE_TARGET"));
    }
    if active.is_null()
        || !safe(r)
        || r.get("workflowRunId").is_some()
        || r["submissionKind"] == "wake"
    {
        return Ok(effective(r));
    }
    let mut next = r.clone();
    if logical || pins.contains(text(&r["actorSessionId"])) {
        next["actorSessionId"] = active.clone();
        if r["senderSessionId"] == r["actorSessionId"] {
            next["senderSessionId"] = active.clone();
        }
    }
    if logical {
        next["targetSessionId"] = active.clone();
    }
    Ok(next)
}

impl Feed {
    fn ordinary_target(&self, id: &str) -> Result<bool> {
        if self
            .sources()
            .model
            .feed_session(id)
            .is_ok_and(|s| s["kind"] != "orchestrator")
        {
            return Ok(true);
        }
        Ok(self
            .shared
            .bindings
            .lock()
            .find_by_session_id(id)
            .map_err(store_error)?
            .is_some_and(|b| b["kind"] != "resident"))
    }
    fn pins(&self) -> Result<IndexSet<String>> {
        self.shared
            .bindings
            .lock()
            .retention_pins()
            .map_err(store_error)
    }
    pub(super) fn resident_target(&self, id: &str) -> Result<bool> {
        Ok(id == "resident:strigoi" || (!self.ordinary_target(id)? && self.pins()?.contains(id)))
    }
    pub(super) fn candidates(&self, id: &str, resident: bool) -> Result<Vec<Value>> {
        let mut records = if resident {
            self.unsettled()?
        } else {
            self.instruction_list(Some(id))?
        };
        records
            .retain(|row| target(row) == id || resident && row.get("logicalRecipient").is_some());
        Ok(records)
    }

    pub(super) fn route(&self, r: &mut Value) -> Result<(Value, bool)> {
        let actor = text(&r["actorSessionId"]);
        let id = text(&r["targetSessionId"]);
        let logical = r.get("logicalRecipient").is_some();
        if !logical && rows(&r["continuations"]).is_empty() {
            let binding = self
                .shared
                .bindings
                .lock()
                .find_by_session_id(actor)
                .map_err(store_error)?;
            if binding.is_some_and(|b| b["kind"] != "resident") && self.ordinary_target(id)? {
                return Ok((effective(r), false));
            }
        }
        let state = self
            .shared
            .bindings
            .lock()
            .resident_state()
            .map_err(store_error)?;
        let pins = self.pins()?;
        if !logical && !pins.contains(actor) && !pins.contains(id) {
            return Ok((effective(r), false));
        }
        if let Some(Value::Object(fields)) =
            self.evidence.observe_instruction(r).map_err(store_error)?
        {
            for (key, value) in fields {
                r[key] = value;
            }
            self.put(r)?;
        }
        if !safe(r) {
            return Err(failure("STRIGOI_INSTRUCTION_ALREADY_RENDERED"));
        }
        Ok((resolve(r, &state, &pins)?, true))
    }

    fn receipt(&self, r: &mut Value, next: &Value, state: &Value) -> Result<()> {
        let prior = effective(r);
        if prior["actorSessionId"] == next["actorSessionId"]
            && prior["targetSessionId"] == next["targetSessionId"]
        {
            return Ok(());
        }
        if !safe(r) || state.get("transition").is_none() {
            return Err(failure("STRIGOI_UNSAFE_CONTINUATION"));
        }
        let mut receipt = json!({"instructionId":r["id"], "originalActorSessionId":r["actorSessionId"],
            "originalTargetSessionId":r["targetSessionId"],"effectiveActorSessionId":next["actorSessionId"],
            "effectiveTargetSessionId":next["targetSessionId"],"transitionId":state["transition"]["id"],
            "incarnation":state["incarnation"],"generation":state["activeGeneration"],"at":self.now()});
        if let Some(sender) = next.get("senderSessionId") {
            receipt["effectiveSenderSessionId"] = sender.clone();
        }
        if r.get("continuations").is_none() {
            r["continuations"] = json!([]);
        }
        r["continuations"]
            .as_array_mut()
            .ok_or_else(|| failure("STRIGOI_UNSAFE_CONTINUATION"))?
            .push(receipt);
        Ok(())
    }

    fn fence(&self, r: &mut Value, next: &Value, worker: &Value, binding: &Value) -> Result<()> {
        let state = self
            .shared
            .bindings
            .lock()
            .resident_state()
            .map_err(store_error)?;
        let latest = resolve(r, &state, &self.pins()?)?;
        let actor = text(&next["actorSessionId"]);
        let id = text(&next["targetSessionId"]);
        if latest["actorSessionId"] != actor || latest["targetSessionId"] != id {
            return Err(failure("STRIGOI_STALE_INCARNATION"));
        }
        if state["desired"] != "enabled" {
            return Err(failure("STRIGOI_SUSPENDED"));
        }
        if state.get("hold").is_some()
            || state.get("transition").is_some()
                && !matches!(text(&state["transition"]["phase"]), "complete" | "aborted")
        {
            return Err(failure("STRIGOI_RECOVERING"));
        }
        let active = &state["activeBinding"]["sessionId"];
        if binding.is_null() {
            return Err(failure("ACTOR_NOT_AUTHORIZED"));
        }
        let resident = binding["kind"] == "resident";
        if resident
            && (*active != actor
                || self.sources().model.feed_session(actor)?["generation"]
                    != state["activeGeneration"])
            || *active == id && worker["generation"] != state["activeGeneration"]
        {
            return Err(failure("STRIGOI_STALE_INCARNATION"));
        }
        grant(binding, worker)?;
        if resident
            && r.get("logicalRecipient").is_none()
            && actor != id
            && worker["kind"] != "orchestrator"
        {
            self.custody.lock().authorize_instruction(
                &self.shared,
                &Agents::feed_controller(binding),
                id,
                &self.now(),
            )?;
        }
        self.receipt(r, next, &state)?;
        r["submissionAttempt"] = json!({"actorSessionId":actor,"targetSessionId":id,
            "generation":worker["generation"].as_u64().unwrap_or(1),"at":self.now(),"outcome":"unknown"});
        self.put(r)?;
        Ok(())
    }

    // Verify the exact rendered attempt again before an automatic Enter.
    pub(crate) fn retry_admitted<T>(
        &self,
        id: &str,
        instruction: &str,
        generation: u64,
        work: impl FnOnce() -> T,
    ) -> Result<T> {
        self.serialized(|| {
            let Some(record) = self.instruction(instruction)? else {
                return Err(failure("SESSION_NOT_FOUND"));
            };
            let next = effective(&record);
            if next["status"] != "rendered" || next["targetSessionId"] != id {
                return Err(failure("SESSION_NOT_ACTIVE"));
            }
            self.with_sender(&next, || {
                self.admitted(id, || {
                    let sources = self.sources();
                    let worker = sources.model.feed_session(id)?;
                    if worker["generation"].as_u64().unwrap_or(1) != generation {
                        return Err(failure("STRIGOI_STALE_INCARNATION"));
                    }
                    let actor = text(&next["actorSessionId"]);
                    if next["brokerOwned"] != true {
                        let binding = sources
                            .model
                            .feed_binding(actor, false)?
                            .unwrap_or_default();
                        grant(&binding, worker)?;
                        if binding["kind"] == "resident"
                            && actor != id
                            && worker["kind"] != "orchestrator"
                        {
                            self.custody.lock().authorize_instruction(
                                &self.shared,
                                &Agents::feed_controller(&binding),
                                id,
                                &self.now(),
                            )?;
                        }
                    }
                    if next["submissionKind"] == "wake" && self.wake_hold(&next)?.is_some() {
                        return Err(failure("WAKE_HELD"));
                    }
                    Ok(work())
                })
            })
        })
    }

    pub(super) fn submit_admitted(
        &self,
        r: &mut Value,
        next: &Value,
        resident: bool,
        submit: impl FnOnce() -> Option<MethodResult>,
    ) -> MethodResult {
        self.with_sender(next,|| {
            let actor = text(&next["actorSessionId"]);
            let id = text(&next["targetSessionId"]);
            let sources = self.sources();
            let worker = sources.model.feed_session(id)?;
            let binding = sources.model.feed_binding(actor,false)?.unwrap_or_default();
            if r["brokerOwned"] != true {grant(&binding,worker)?;}
            let write = || {
                // This hold never reaches the composer. Decide it before the
                // fence, which would otherwise record an uncertain write.
                if next["submissionKind"] == "wake" && let Some((reason,obsolete)) = self.wake_hold(next)? {
                    return Ok(json!({"state":if obsolete {"cancelled"} else {"queued"},"wakeHold":reason}));
                }
                if resident {self.fence(r,next,worker,&binding)?;}
                // Preflight ran outside this permit. Only the synchronous,
                // epoch-checked composer operation can render here.
                let result = submit().unwrap_or_else(||Ok(recovered(worker)));
                if resident && (result.as_ref().is_ok_and(|v| matches!(text(&v["state"]), "queued"|"undelivered"))
                    || result.as_ref().is_err_and(|e|
                        // The runtime raises a wake hold only before it writes.
                        e.code.starts_with("wake-")
                        || e.code == "SESSION_BUSY" && e.message == "A human controller currently owns this thread")) {
                    r["submissionAttempt"]["outcome"] = json!("refused");
                    self.put(r)?;
                }
                result
            };
            if resident && id != actor && self.pins()?.contains(id) {
                self.admitted(id, write)
            } else { write() }
        })
    }
}
fn grant(binding: &Value, worker: &Value) -> Result<()> {
    if binding.is_null() {
        return Err(failure("ACTOR_NOT_AUTHORIZED"));
    }
    if !Agents::feed_allows(
        binding,
        "thread.enqueue",
        worker["sessionId"].as_str(),
        &worker["cwd"],
    ) {
        return Err(failure("CAPABILITY_DENIED"));
    }
    Ok(())
}
pub(super) fn recovered(worker: &Value) -> Value {
    if matches!(text(&worker["executionState"]), "active" | "starting") {
        json!({"state":"queued","hold":"provider-starting","detail":"Provider runtime unavailable"})
    } else {
        json!({"state":"undelivered","hold":"worker-terminal","detail":"The worker is terminal and cannot consume this instruction"})
    }
}
