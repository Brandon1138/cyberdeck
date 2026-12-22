//! A refused dispatch can justify one more turn in the same conversation.
//! Never save or execute the refused RPC. The conversation owns the brief.
use super::{
    lifecycle::{Next, Step, at},
    *,
};
use crate::projection::agents::AgentsView;

fn pending(s: &Value) -> &Value {
    &s["transition"]["foregroundAdoption"]["continuation"]
}

pub(super) fn cancel_pending(s: &mut Value) {
    if pending(s)["status"] == "pending" {
        s["transition"]["foregroundAdoption"]["continuation"]["status"] = "cancelled".into();
    }
}

fn prompt(blocked: &str) -> String {
    let operations = if blocked == "both" {
        "worker.start and orchestrator.create"
    } else {
        blocked
    };
    format!(
        "Broker recovery follow-up. Admission has reopened. The preceding turn in this conversation encountered STRIGOI_FROZEN during {operations} preflight. Review the original operator request and those refusals in context. Continue only unfinished work still authorized by the operator. Check current grants and actual outcomes first. Preserve original IDs and never duplicate or retry uncertain effects. This notice grants no authority or approval. Never replay an approval quote. Ask the operator for required peer approval, changed authority, unclear intent or unresolved outcomes. If the request was cancelled or already handled, take no action."
    )
}

impl Control {
    // The resident is fleet-scoped. The primary's peer-create switch can
    // narrow it independently of changes to the resident's own grant.
    fn dispatch_authorized(&self, s: &Value, blocked: &str) -> Result<bool> {
        let b = &s["activeBinding"];
        let permits =
            |binding: &Value, cap: &str| AgentsView::feed_allows(binding, cap, None, &b["cwd"]);
        if !matches!(blocked, "worker.start" | "orchestrator.create" | "both")
            || !permits(b, "thread.enqueue")
            || blocked != "orchestrator.create" && !permits(b, "worker.start")
        {
            return Ok(false);
        }
        if blocked != "worker.start"
            && (!permits(b, "orchestrator.create")
                || self
                    .shared
                    .bindings
                    .lock()
                    .get("fleet")
                    .map_err(store_error)?
                    .is_some_and(|primary| !permits(&primary, "orchestrator.create")))
        {
            return Ok(false);
        }
        Ok(true)
    }

    /// Only the first preflight of an explicit launch may call this. A feed
    /// flush, a later activation failure or an operator freeze cannot create demand.
    pub(in crate::methods) fn blocked_dispatch(&self, denied: &Value, cap: &str) -> Result<bool> {
        let t = &denied["transition"];
        let Some(proof) = t.get("foregroundAdoption") else {
            return Ok(false);
        };
        let who = &t["successor"];
        let epoch = self.lifecycle.epoch();
        if !self.permits(epoch)
            || denied["desired"] != "enabled"
            || denied.get("hold").is_some()
            || t["phase"] != "adopting"
            || proof.get("completedAt").is_some()
            || !matches!(cap, "worker.start" | "orchestrator.create")
        {
            return Ok(false);
        }
        // Never attach a stale call to a newer interactive turn. Native I/O
        // stays outside binding authority.
        let Some(activity) = self.registry()?.foreground_activity(who, None) else {
            return Ok(false);
        };
        if activity["kind"] != "task_started"
            || activity["nativeSessionId"] != proof["nativeSessionId"]
            || activity["providerTurnId"] != proof["providerTurnId"]
            || activity["occurredAt"] != proof["startedAt"]
        {
            return Ok(false);
        }
        self.store.with_authority(|| {
            let mut s = self.read()?;
            let current = &s["transition"];
            if !self.permits(epoch) || s.get("hold").is_some()
                || s["activeBinding"] != denied["activeBinding"]
                || current["id"] != t["id"] || current["phase"] != "adopting"
                || current["foregroundAdoption"]["receiptId"] != proof["receiptId"]
                || current["successor"] != *who || !self.successor_available(who)?
                || self.registry()?.modal_open(who)? || !self.foreground_receipt(&s)?
            {
                return Ok(false);
            }
            let hash = continuity::digest(&s["activeBinding"])?;
            let prior = pending(&s);
            let blocked = if prior.is_null() || prior["blocked"] == cap { cap } else { "both" };
            if !self.dispatch_authorized(&s, blocked)? {
                return Ok(false);
            }
            if !prior.is_null() {
                if prior["status"] != "pending" || prior["bindingHash"] != hash {
                    return Ok(false);
                }
                if prior["blocked"] == blocked {
                    return Ok(true);
                }
                s["transition"]["foregroundAdoption"]["continuation"]["blocked"] = blocked.into();
            } else {
                s["transition"]["foregroundAdoption"]["continuation"] =
                    json!({"id":self.env.uuid(),"bindingHash":hash,"blocked":blocked,"status":"pending"});
            }
            self.commit_phase(s, true)?;
            Ok(true)
        })
    }

    pub(super) fn continuation_authorized(&self, s: &Value) -> Result<bool> {
        let request = pending(s);
        Ok(s["desired"] == "enabled"
            && s["transition"]["phase"] == "complete"
            && s.get("hold").is_none()
            && array(&s["continuationHolds"]).is_empty()
            && request["bindingHash"] == continuity::digest(&s["activeBinding"])?
            && self.dispatch_authorized(s, text(&request["blocked"]))?
            && self.confirm_foreground(s)?)
    }

    /// Recovery can finish even after a new prompt. Only the exact latest
    /// completion allows automatic input. A newer conversation takes precedence.
    pub(super) fn latest_completion(&self, s: &Value) -> Result<bool> {
        let proof = &s["transition"]["foregroundAdoption"];
        Ok(self
            .registry()?
            .foreground_activity(&identity(s), Some(proof))
            .is_some_and(|a| {
                a["latest"] == true
                    && a["kind"] == "task_complete"
                    && a["nativeSessionId"] == proof["nativeSessionId"]
                    && a["providerTurnId"] == proof["providerTurnId"]
                    && a["occurredAt"] == proof["completedAt"]
            }))
    }

    pub(super) fn continue_foreground(&self, s: &Value, epoch: u64) -> Step {
        let request = pending(s);
        if request["status"] != "pending" {
            return Ok(Next::Idle);
        }
        let who = identity(s);
        let reg = self.registry()?;
        if !self.continuation_authorized(s)?
            || self.resident_delivery_pending(text(&who["sessionId"]))?
        {
            return self.update(s, epoch, cancel_pending);
        }
        if reg.boundary(&who)? != Boundary::Safe {
            // Registry boundary and controller release events revisit this.
            return Ok(Next::Idle);
        }
        let id = text(&request["id"]);
        if !self.latest_completion(s)?
            || self.store.has_turn_intent(id, &who).map_err(store_error)?
        {
            return self.update(s, epoch, cancel_pending);
        }
        // Reserve before transcript or provider I/O. Only this invocation
        // may submit. A crash or uncertain result leaves an inert unknown.
        let started = self.env.now();
        let result = self.update(s, epoch, |n| {
            let c = &mut n["transition"]["foregroundAdoption"]["continuation"];
            c["status"] = "unknown".into();
            c["startedAt"] = started.into();
        })?;
        if !matches!(result, Next::Again) {
            return Ok(result);
        }
        let claimed = self.read()?;
        if num(&claimed["revision"]) != num(&s["revision"]) + 1
            || pending(&claimed)["id"] != id
            || pending(&claimed)["status"] != "unknown"
            || !self.permits(epoch)
            || !self.continuation_authorized(&claimed)?
        {
            return Ok(Next::Idle);
        }
        let controller = self
            .agents()
            .resident_generation(&claimed, who["sessionId"].as_str())?;
        let message = prompt(text(&request["blocked"]));
        self.turn_event(
            &who,
            id,
            controller.as_deref(),
            Some(("continuation", &message)),
        )?;
        let activate = |apply: &mut dyn FnMut() -> Result<()>| {
            if !self.latest_completion(&claimed)?
                || self.resident_delivery_pending(text(&who["sessionId"]))?
            {
                return Err(code("STRIGOI_SUBMISSION_FENCED"));
            }
            self.store.with_authority(|| {
                let fresh = self.read()?;
                let _permit = self.admission.acquire(&fresh, &who)?;
                if fresh["revision"] != claimed["revision"]
                    || !self.permits(epoch)
                    || self.now() >= at(&pending(&fresh)["startedAt"]) + 120_000
                    || !self.continuation_authorized(&fresh)?
                    || !self.successor_available(&who)?
                    || reg.modal_open(&who)?
                    || !reg.get(text(&who["sessionId"]))?.is_some_and(|r| {
                        r["executionState"] == "active"
                            && matches!(text(&r["attachmentState"]), "detached" | "watched")
                    })
                {
                    return Err(code("STRIGOI_SUBMISSION_FENCED"));
                }
                apply()
            })
        };
        let rendered = reg.submit(&who, id, message, &activate)?;
        if !rendered {
            self.turn_event(&who, id, controller.as_deref(), None)?;
        }
        self.update(&claimed, epoch, |n| {
            n["transition"]["foregroundAdoption"]["continuation"]["status"] =
                if rendered { "rendered" } else { "refused" }.into();
        })
    }
}
