use super::*;
use crate::{methods::notify::Feed, store::InstructionStore};
use parking_lot::Mutex;

pub use crate::runtime::contract::{LaunchOutcome, LaunchReservation};
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    Safe,
    Busy,
    Modal,
}

/// RT-SEAM(rt-session-core): implement on the broker-owned registry + orchestrator
/// manager. Blocking-worker port. No request parameter can supply launch ownership.
pub trait SessionStarter: Send + Sync {
    fn get(&self, id: &str) -> Result<Option<Value>>;
    fn launch_outcome(&self, reservation: &LaunchReservation, generation: u64) -> LaunchOutcome;
    /// Return the current registry truth synchronously without provider I/O.
    fn modal_open(&self, who: &Value) -> Result<bool>;
    fn retired(&self, who: &Value) -> Result<bool>;
    fn boundary(&self, who: &Value) -> Result<Boundary>;
    fn prepare_resident(&self, selection: &Value) -> MethodResult;
    /// Record the assigned generation before spawn. The final synchronous spawn must
    /// take place inside activate, with no preparation or async I/O under authority.
    fn start(
        &self,
        request: Value,
        reservation: LaunchReservation,
        record: &dyn Fn(u64) -> Result<()>,
        activate: &Activation<'_>,
    ) -> Result<()>;
    fn stop(&self, who: &Value) -> Result<()>;
    fn observe(&self, binding: &Value, record: &Value) -> Result<()>;
    /// Preflight outside authority, final composer write inside activate. The session
    /// owner returns false only on definite refusal, true on render, and errors on uncertainty.
    fn submit(
        &self,
        who: &Value,
        id: &str,
        prompt: String,
        activate: &Activation<'_>,
    ) -> Result<bool>;
    /// Recover exactly the sealed outstanding worker inventory
    /// under the current controller, using the broker's existing credential custodian.
    fn recover_workers(
        &self,
        control: &Control,
        who: &Value,
        workers: &[Value],
        validate: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<Value>> {
        let current = || {
            validate()?;
            if !control.runtime.owns(text(&who["sessionId"])) {
                return Err(internal("STRIGOI_STALE_RECOVERY"));
            }
            Ok(())
        };
        crate::methods::leases::workers::recovery::recover(
            control.shared.clone(),
            self,
            who,
            workers,
            &current,
        )
    }
    /// Deliver registry boundary changes, pending launch and turn evidence,
    /// including updates without a visible screen change, after releasing locks.
    fn subscribe(&self, wake: Arc<dyn Fn(&str) + Send + Sync>) -> Box<dyn FnOnce() + Send>;
}
pub type Activation<'a> = dyn Fn(&mut dyn FnMut() -> Result<()>) -> Result<()> + 'a;

pub(super) struct Broker;
impl Runtime for Broker {
    fn legacy_probe(&self, _: &Value, r: &Value) -> MethodResult {
        legacy::probe(r)
    }
}

impl Control {
    /// RT-SEAM(rt-session-core): call on an ordinary operator stop. The
    /// registry's own stopResidentProcess must bypass the hook.
    pub fn before_stop(self: &Arc<Self>, id: &str) -> Result<()> {
        let s = match self.read() {
            Err(err) if err.code == "STRIGOI_CORRUPT_STATE" => return Ok(()),
            result => result?,
        };
        if s["desired"] == "enabled"
            && (s["activeBinding"]["sessionId"] == id
                || s["transition"]["successor"]["sessionId"] == id)
        {
            let result =
                self.set_desired("suspended", &format!("stop:{}", self.env.uuid()), Some(id));
            if result.is_err() {
                self.wake()
            }
            result?;
        }
        Ok(())
    }
    /// Never resume a retained resident in place through a generic session request.
    pub fn before_resume(&self, id: &str) -> Result<()> {
        if self.record(id)?.is_none_or(|r| r["kind"] != "orchestrator") {
            return Ok(());
        }
        if self
            .shared
            .bindings
            .lock()
            .find_by_session_id(id)
            .map_err(store_error)?
            .is_some_and(|b| b["kind"] != "resident")
        {
            return Ok(());
        }
        if self.store.pins().map_err(store_error)?.contains(id) {
            return Err(RpcError::new(
                "STRIGOI_RESUME_REQUIRES_LIFECYCLE",
                "STRIGOI_RESUME_REQUIRES_LIFECYCLE: use cyberdeck strigoi resume; retained incarnations cannot resume in place",
            ));
        }
        Ok(())
    }
    pub(super) fn feed(&self) -> Result<Arc<Feed>> {
        self.shared
            .coordination
            .feed
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| RpcError::new("METHOD_NOT_FOUND", "Instruction queue is unavailable"))
    }
    pub(super) fn mailbox(&self) -> &Mutex<InstructionStore> {
        self.instructions
            .get_or_init(|| Mutex::new(InstructionStore::new(&self.shared.ctx.state_dir)))
    }
    pub(super) fn record(&self, id: &str) -> Result<Option<Value>> {
        if let Some(reg) = self.runtime.sessions() {
            return reg.get(id);
        }
        Ok(self
            .agents()
            .retained_sessions()?
            .into_iter()
            .find(|r| r["id"] == id)
            .map(|r| r.as_ref().clone()))
    }
    pub(super) fn inspect(&self) -> MethodResult {
        let mut state = self.read()?;
        self.lifecycle.inspect(&mut state);
        let id = state["activeBinding"]["sessionId"]
            .as_str()
            .or_else(|| state["transition"]["successor"]["sessionId"].as_str());
        let runtime = id.and_then(|id| self.record(id).ok().flatten());
        let owned = id.is_some_and(|id| self.runtime.owns(id));
        let adopted = array(&state["continuityReceipts"]).iter().any(|r| {
            let who = &r["adoption"]["identity"];
            id.is_some()
                && who["sessionId"].as_str() == id
                && who["generation"] == state["activeGeneration"]
                && r["packet"]["sha256"] == state["transition"]["packet"]["sha256"]
        });
        let t = &state["transition"];
        let transitioning = !t.is_null() && t["adoptionDeferred"] != true && !terminal(t);
        let ready = owned
            && runtime.as_ref().is_some_and(|r| {
                r["executionState"] == "active"
                    && r.get("exitCode").is_some_and(Value::is_null)
                    && r["generation"] == state["activeGeneration"]
            })
            && self
                .runtime
                .sessions()
                .is_some_and(|reg| matches!(reg.modal_open(&identity(&state)), Ok(false)));
        let mut out = json!({"state":state});
        if let Some(r) = runtime {
            out["runtime"] = r
        }
        out["ownership"] = json!(if owned {
            "owned"
        } else if id.is_some() {
            "unknown"
        } else {
            "none"
        });
        out["readiness"] = json!(if state.get("hold").is_some()
            || transitioning
            || state["desired"] != "enabled"
            || state.get("activeBinding").is_none()
            || !ready
        {
            if state.get("selection").is_some() {
                "held"
            } else {
                "unconfigured"
            }
        } else if adopted {
            "ready"
        } else {
            "passive"
        });
        out["adoption"] = json!(if adopted {
            "acknowledged"
        } else if state.get("latestPacket").is_some() || num(&state["incarnation"]) > 1 {
            "pending"
        } else {
            "not-required"
        });
        out["usage"] = json!("unknown");
        Ok(out)
    }
    pub(super) fn configure(&self, mut selection: Value, id: &str) -> MethodResult {
        remove(&mut selection, "mutationId");
        self.runtime.validate_selection(&selection)?;
        let state = self.read()?;
        let controller = self.agents().resident_generation(&state, None)?;
        self.store
            .verify_continuity(&state, controller.as_deref())
            .map_err(store_error)?;
        self.store.with_authority(|| {
            let mut s = self.read()?;
            if s["selection"] == selection {
                return Ok(());
            }
            if s.get("activeBinding").is_some() || s["transition"].get("successor").is_some() {
                return Err(code("STRIGOI_CONFIGURATION_IN_USE"));
            }
            s["selection"] = selection;
            s["desired"] = "enabled".into();
            remove(&mut s, "transition");
            remove(&mut s, "hold");
            self.save(s, id).map(drop)
        })?;
        self.inspect()
    }
    pub(super) fn submit(&self, p: &Value) -> MethodResult {
        let feed = self.feed()?;
        let id = p["messageId"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| self.env.uuid());
        let row = feed.accept_resident(text(&p["message"]), &id, || {
            self.read()?["activeBinding"]["sessionId"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| code("STRIGOI_NOT_CONFIGURED"))
        })?;
        self.flush_resident()?;
        self.mailbox()
            .lock()
            .get(text(&row["id"]))
            .map_err(store_error)?
            .ok_or_else(|| internal("Missing instruction"))
    }
}
