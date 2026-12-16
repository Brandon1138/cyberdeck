use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(super) struct Lifecycle {
    running: AtomicBool,
}

impl Control {
    pub(crate) fn quiesce(&self) {
        // Close and drain outside authority. A corrupt shard must not prevent
        // unrelated ordinary controllers from starting.
        if let Ok(state) = self.read() {
            if state.get("activeBinding").is_some() {
                self.admission.freeze(&identity(&state));
            }
            if let Some(next) = state["transition"].get("successor") {
                self.admission.freeze(next);
            }
        }
    }
    pub(crate) fn start(self: &Arc<Self>) {
        self.lifecycle.running.store(true, Ordering::Release);
        self.wake();
    }
    pub(crate) fn dispose(&self) {
        self.lifecycle.running.store(false, Ordering::Release);
        self.quiesce();
    }
    pub(super) fn wake(self: &Arc<Self>) {
        if !self.lifecycle.running.load(Ordering::Acquire) {
            return;
        }
        let control = self.clone();
        let reconcile = move || {
            if let Err(e) = control.resolve_assigned() {
                tracing::warn!(code=%e.code, "Strigoi lifecycle held");
            }
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            crate::server::writers::spawn(reconcile);
        } else {
            reconcile();
        }
    }

    // Existing passive reservation only. Absence of ownership never permits
    // another launch. The response to resume is the pre-reconciliation intent.
    fn resolve_assigned(&self) -> Result<()> {
        self.store.with_authority(|| {
            if !self.lifecycle.running.load(Ordering::Acquire) { return Ok(()); }
            let mut state = self.read()?;
            let next = &state["transition"]["successor"];
            if state["desired"] != "enabled" || state.get("hold").is_some()
                || state.get("activeBinding").is_some() || state["transition"]["phase"] != "launching"
                || next.is_null() || state["transition"].get("predecessor").is_some()
                || self.runtime.owns(text(&next["sessionId"])) { return Ok(()); }
            // RT-SEAM(rt-jobs): owned execution, proven launch failure and confirmed
            // retirement require the live registry's launchOutcome/residentRetirement.
            state["hold"] = json!({"code":"launch-ownership-unresolved",
                "detail":"Launch outcome has no matching owned execution or proven failure; do not start another process.","sourceIds":[]});
            self.save(state, &self.env.uuid())?;
            Ok(())
        })
    }
}
