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

impl Context<'_> {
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
        let Some(r) = self
            .session(id)
            .filter(|r| r["exitCode"].is_null() && r["attentionState"] != "interrupted")
        else {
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
