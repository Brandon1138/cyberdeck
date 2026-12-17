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
    pub(in crate::methods) fn mutation_permit(&self, actor: &str) -> Result<Option<Permit<'_>>> {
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
        if state["activeBinding"]["sessionId"] != actor
            || self
                .sources()
                .model
                .feed_session(actor)
                .ok()
                .is_none_or(|s| s["generation"].as_u64().unwrap_or(1) != state["activeGeneration"])
        {
            return Err(RpcError::new(
                "STRIGOI_STALE_INCARNATION",
                "STRIGOI_STALE_INCARNATION",
            ));
        }
        self.admission.acquire(&state, &identity(&state)).map(Some)
    }
}

// Synchronous service calls share the resident mutation's scope on this
// blocking thread. Never transfer it across tasks or through a queued RPC.
struct Scope {
    owner: *const Feed,
    actor: String,
    after: Vec<String>,
}
thread_local! {
    static SCOPES: std::cell::RefCell<Vec<Scope>> = const { std::cell::RefCell::new(Vec::new()) };
}
struct Pop;
impl Drop for Pop {
    fn drop(&mut self) {
        SCOPES.with_borrow_mut(|stack| {
            stack.pop();
        });
    }
}
impl Feed {
    pub(in crate::methods) fn admitted<T>(
        &self,
        actor: &str,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if SCOPES.with_borrow(|stack| {
            stack
                .last()
                .is_some_and(|s| std::ptr::eq(s.owner, self) && s.actor == actor)
        }) {
            return work();
        }
        let Some(permit) = self.mutation_permit(actor)? else {
            return work();
        };
        SCOPES.with_borrow_mut(|stack| {
            stack.push(Scope {
                owner: self,
                actor: actor.to_owned(),
                after: vec![],
            })
        });
        let pop = Pop;
        let result = work();
        let deferred = SCOPES
            .with_borrow_mut(|stack| {
                stack
                    .last_mut()
                    .map(|scope| std::mem::take(&mut scope.after))
            })
            .ok_or_else(|| internal("Missing resident admission scope"))?;
        drop(pop);
        drop(permit);
        // Even a failed mutation can have committed an instruction. Run every
        // deferred flush, reporting the first failure after draining the rest.
        let mut done = Ok(());
        for id in deferred {
            done = done.and(self.flush_instructions(&id).map(drop));
        }
        done?;
        result
    }

    pub(super) fn with_sender<T>(&self, r: &Value, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let actor = text(&r["actorSessionId"]);
        self.admitted(actor, || {
            if let Some(sender) = r["senderSessionId"].as_str().filter(|s| *s != actor) {
                self.admitted(sender, work)
            } else {
                work()
            }
        })
    }

    pub(super) fn defer(&self, id: &str) -> bool {
        SCOPES.with_borrow_mut(|stack| {
            let Some(scope) = stack.last_mut().filter(|s| std::ptr::eq(s.owner, self)) else {
                return false;
            };
            scope.after.push(id.to_owned());
            true
        })
    }
}
