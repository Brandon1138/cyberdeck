//! Sealed inventory recovery never dispatches work, widens grants, or treats a
//! durable receipt as proof of in-memory custody.
use super::*;
use crate::{methods::strigoi::SessionStarter, store::OrchestratorStore};

fn stale() -> RpcError {
    RpcError::new("STRIGOI_STALE_RECOVERY", "STRIGOI_STALE_RECOVERY")
}

pub(crate) fn recover<R: SessionStarter + ?Sized>(
    shared: Arc<Shared>,
    registry: &R,
    who: &Value,
    workers: &[Value],
    validate: &dyn Fn() -> Result<(), RpcError>,
) -> Result<Vec<Value>, RpcError> {
    let actor = text(&who["sessionId"]);
    let revalidate = || {
        validate()?;
        registry
            .get(actor)?
            .filter(|r| r["generation"] == who["generation"] && r["exitCode"].is_null())
            .ok_or_else(stale)
    };
    let service = Service::new(shared.clone());
    let control = service.local.lock().control.clone();
    let _exclusive = control.blocking_write();
    OrchestratorStore::with_binding_authority(&shared.ctx.state_dir, || {
        let record = revalidate()?;
        service.run(vec![Arc::new(record)], |cx| {
            let b = cx
                .binding(actor)?
                .filter(|b| b["kind"] == "resident")
                .ok_or_else(|| internal("STRIGOI_LIVENESS_REQUIRED"))?;
            cx.observe_owner(&b, true)?;
            Ok(Value::Null)
        })?;
        let mut holds = vec![];
        for prior in workers {
            revalidate()?;
            let worker = registry.get(text(&prior["subjectId"]))?.map(Arc::new);
            let held = service.run(worker.into_iter().collect(), |cx| {
                let binding = cx
                    .binding(actor)?
                    .filter(|b| b["kind"] == "resident")
                    .ok_or_else(|| internal("STRIGOI_STALE_INCARNATION"))?;
                cx.recover_member(&binding, prior, &|| revalidate().map(drop))
            })?;
            if !held.is_null() {
                holds.push(held)
            }
        }
        revalidate()?;
        Ok(holds)
    })
    .map_err(store_error)?
}

// A provider can answer before a deliberate session stop, while the lease
// journal still says "working". Require the entire first-generation history
// and its matching canonical turn. No inferred success, lease or new delivery.
pub(super) fn retained_first_reply(row: &Value, ledger: &Value, events: &[Value]) -> bool {
    let Some([turn]) = ledger["turns"].as_array().map(Vec::as_slice) else {
        return false;
    };
    let [prompt, created, answer, extra @ .., stop, exit] = events else {
        return false;
    };
    let lifecycle = |e: &Value| e["kind"] == "lifecycle" && e["source"] == "broker";
    let recorded = match extra {
        [] => true,
        [event] => lifecycle(event) && event["data"]["completionTarget"] == 1,
        _ => false,
    };
    let data = &answer["data"];
    recorded
        && events.iter().all(|e| e["sessionId"] == row["id"])
        && events
            .windows(2)
            .all(|pair| num(&pair[0]["cursor"]) < num(&pair[1]["cursor"]))
        && prompt["kind"] == "prompt"
        && prompt["source"] == "human"
        && prompt["data"]["initial"] == true
        && lifecycle(created)
        && created["data"]["executionState"] == "active"
        && created["data"]["provider"] == row["provider"]
        && ledger["completedTurns"] == 1
        && ledger["canonicalTurns"] == 1
        && ledger["instructionTargets"]
            .as_array()
            .is_some_and(Vec::is_empty)
        && answer["kind"] == "turn"
        && answer["source"] == "provider"
        && !text(&answer["id"]).is_empty()
        && turn["id"] == answer["id"]
        && turn["sessionId"] == row["id"]
        && turn["data"]["turnNumber"] == 1
        && turn["data"]["outcome"] == data["outcome"]
        && data["provider"] == row["provider"]
        && data["turnNumber"] == 1
        && data["transport"] == "provider-native"
        && data
            .get("outcome")
            .is_none_or(|status| status == "completed")
        && !text(&answer["text"]).trim().is_empty()
        && lifecycle(stop)
        && stop["data"]["phase"] == "requested"
        && lifecycle(exit)
        && exit["data"]["exitCode"] == row["exitCode"]
}

impl Context<'_> {
    fn stopped_after_reply(
        &self,
        binding: &Value,
        prior: &Value,
        subject: &Value,
        row: &Value,
    ) -> bool {
        let id = text(&prior["subjectId"]);
        if subject["lifecycle"] != "working"
            || subject["lease"]["state"] != "orphaned"
            || subject["lease"]["version"] != prior["lease"]["version"]
            || row["kind"] != "worker"
            || row["generation"] != 1
            || row["executionState"] != "cancelled"
            // Broker shutdown preserves "done". A direct stop of an idle worker records "stopped".
            || !matches!(text(&row["attentionState"]), "done" | "stopped")
            || (row["exitCode"] != 0 && row["exitCode"] != 143)
            || !row["childIds"].as_array().is_some_and(Vec::is_empty)
            || !["worker.start", "thread.read", "thread.enqueue"]
                .iter()
                .all(|cap| live::allows(binding, cap, &row["cwd"]))
            || event::summary(self.state(), id) != (false, 0)
            || self
                .state()
                .checkpoints
                .values()
                .any(|cp| cp["workerId"] == id && cp["state"] == "pending")
        {
            return false;
        }
        let mut inbox = crate::store::InstructionStore::new(&self.shared.ctx.state_dir);
        if !inbox
            .list(Some(id))
            .is_ok_and(|instructions| instructions.is_empty())
        {
            return false;
        }
        // Avoid waiting on a transcript publisher while holding coordination authority.
        let Some(mut transcript) = self.shared.transcript.try_lock() else {
            return false;
        };
        let Ok(ledger) = transcript.read_completion_ledger(id) else {
            return false;
        };
        // At most six records qualify. Fetch one extra to reject truncation.
        let Ok(history) = transcript.read(id, 0, 7) else {
            return false;
        };
        history["events"]
            .as_array()
            .is_some_and(|events| retained_first_reply(row, &ledger, events))
    }

    pub(super) fn recover_member(
        &mut self,
        binding: &Value,
        prior: &Value,
        validate: &dyn Fn() -> Result<(), RpcError>,
    ) -> MethodResult {
        let id = text(&prior["subjectId"]);
        let owner = controller(binding);
        let cid = text(&owner["controllerId"]);
        if prior["lease"]["controller"]["controllerId"] != cid {
            return Ok(Value::Null);
        }
        let hold =
            |code: &str, detail: &str| Ok(json!({"code":code,"detail":detail,"sourceIds":[id]}));
        let Some(subject) = self.subject(id).filter(|s| {
            s["lease"]["controller"]["controllerId"] == cid
                && num(&s["lease"]["version"]) >= num(&prior["lease"]["version"])
                && s["lease"]["state"] != "released"
        }) else {
            return hold(
                "worker-ownership-changed",
                "Captured ownership is no longer current; no recovery attempted.",
            );
        };
        if subject["lifecycle"] == "done" {
            return Ok(Value::Null);
        }
        if self
            .session(id)
            .is_some_and(|row| self.stopped_after_reply(binding, prior, &subject, row))
        {
            validate()?;
            return Ok(Value::Null);
        }
        let Some(r) = self.session(id).filter(|r| {
            r["exitCode"].is_null()
                && r["attentionState"] != "interrupted"
                && r["executionState"] != "cancelled"
        }) else {
            return hold(
                "worker-interrupted",
                "Worker process is unavailable. Retained results remain readable; work was not re-dispatched.",
            );
        };
        if !["worker.start", "thread.read", "thread.enqueue"]
            .iter()
            .all(|cap| live::allows(binding, cap, &r["cwd"]))
        {
            return hold(
                "worker-grant-changed",
                "Current grant does not authorize recovery of this worker.",
            );
        }
        if terminal(&subject) {
            return Ok(Value::Null);
        }
        if let Some(token) = self
            .credential(cid, id)
            .filter(|t| t.version == num(&subject["lease"]["version"]))
            .map(|t| t.token.clone())
        {
            let m = Mutation {
                id: &format!("strigoi:renew:{}", self.id()),
                op: "renew",
                actor: &owner,
                reason: "Strigoi succession retains usable custody",
            };
            validate()?;
            if self.mutate_one(&m, id, Some(&token), None)?["outcomes"][0]["code"]
                == "ALREADY_CONTROLLED"
            {
                return Ok(Value::Null);
            }
            self.local.credentials.remove(&(cid.into(), id.into()));
        }
        let Some(s) = self.subject(id).filter(|s| {
            s["lease"]["controller"]["controllerId"] == cid
                && matches!(text(&s["lease"]["state"]), "orphaned" | "expired")
        }) else {
            return hold(
                "worker-custody-unavailable",
                "No usable credential and no currently eligible prior lease; retry after existing liveness recovery.",
            );
        };
        // One serializer owns the membership/version check, token creation and
        // commit. Only publish the ephemeral token once the append succeeds.
        let m = Mutation {
            id: &format!("strigoi:adopt:{}", self.id()),
            op: "adopt",
            actor: &owner,
            reason: "Recover eligible prior Strigoi ownership",
        };
        let now = self.now();
        let (next, mut out) = self.with_new_controller(s.clone(), &owner, &now, "ACQUIRED");
        let audit = self.audit(&m, Some(&s), &next, "ACQUIRED");
        let observation = self.connected(&owner, &now, "atomic adopt call");
        let ephemeral = out.clone();
        remove(&mut out, "leaseToken");
        let mut receipt = result(m.id, m.op, vec![out])?;
        receipt["committed"] = true.into();
        validate()?;
        self.persist(
            m.id,
            m.op,
            &receipt,
            json!({"subjects":[next],"audits":[audit],"liveness":[observation]}),
            None,
        )?;
        self.cache(cid, id, &ephemeral);
        Ok(Value::Null)
    }
}
