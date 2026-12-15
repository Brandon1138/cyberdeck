use super::*;
use crate::methods::strigoi::{admission::Permit, identity};

impl Feed {
    pub(super) fn admit(&self, method: &str, p: &Value) -> Result<Option<Permit<'_>>> {
        let actor = text(&p["actorSessionId"]);
        match method {
            "agent.notifications.peek" => {
                self.sources().model.feed_binding(actor, false)?;
                Ok(None)
            }
            "agent.notifications.configure"
            | "agent.notifications.read"
            | "agent.notifications.notice"
            | "agent.attention.arm"
            | "agent.attention.cancel" => self.mutation_permit(actor),
            _ => Ok(None),
        }
    }

    // Read admission verifies generation and historical pins. The live
    // barrier additionally fences a freeze *before* desired state changes.
    // Always acquire before entering the notification writer, so a drain
    // never waits on an operation that needs a lock held by the freezer.
    pub(super) fn mutation_permit(&self, actor: &str) -> Result<Option<Permit<'_>>> {
        let binding = self.sources().model.feed_binding(actor, false)?;
        if binding.as_ref().is_none_or(|b| b["kind"] != "resident") {
            return Ok(None);
        }
        let state = self
            .shared
            .bindings
            .lock()
            .resident_state()
            .map_err(store_error)?;
        if state["activeBinding"]["sessionId"] != actor {
            return Err(RpcError::new(
                "STRIGOI_STALE_INCARNATION",
                "STRIGOI_STALE_INCARNATION",
            ));
        }
        self.admission.acquire(&state, &identity(&state)).map(Some)
    }
}
