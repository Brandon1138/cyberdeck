mod activation;
mod evidence;
mod manager;
use super::*;
use crate::{methods::notify::Feed, store::InstructionStore};
use crate::{
    methods::sessions::core::SessionCore,
    runtime::contract::{RegistryError, SessionLifecyclePort, SessionLookupPort, SessionUpdate},
};
use parking_lot::Mutex;
use std::sync::Weak;

pub use crate::runtime::contract::{LaunchOutcome, LaunchReservation};
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    Safe,
    Busy,
    Modal,
}

/// Blocking-worker port. No request parameter can supply launch ownership.
pub trait SessionStarter: Send + Sync {
    fn get(&self, id: &str) -> Result<Option<Value>>;
    fn launch_outcome(&self, reservation: &LaunchReservation, generation: u64) -> LaunchOutcome;
    /// Return the current registry truth synchronously without provider I/O.
    fn modal_open(&self, who: &Value) -> Result<bool>;
    fn retired(&self, who: &Value) -> Result<bool>;
    fn boundary(&self, who: &Value) -> Result<Boundary>;
    /// Only provider-native, binding-checked foreground activity. Never supplied by an RPC.
    fn foreground_activity(&self, _who: &Value, _expected: Option<&Value>) -> Option<Value> {
        None
    }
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
    /// Only operator stops change desired state. Lifecycle stops bypass this hook.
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
        // A receipt records review. Until succession completes, the admission
        // gate still blocks mutations, even for an acknowledged deferred turn.
        let transitioning =
            !t.is_null() && !terminal(t) && (t["adoptionDeferred"] != true || adopted);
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
                // Model and effort are what renewal relaunches with, so changing them leaves the
                // running incarnation alone and takes effect at the next renewal.
                if s["selection"]["provider"] != selection["provider"]
                    || s["selection"]["cwd"] != selection["cwd"]
                {
                    return Err(code("STRIGOI_CONFIGURATION_IN_USE"));
                }
                s["selection"] = selection;
                return self.save(s, id).map(drop);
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

struct Live {
    core: Arc<SessionCore>,
    shared: Arc<Shared>,
    manager: manager::Resident,
    subscription: Mutex<Weak<()>>,
}

fn rpc(e: RegistryError) -> RpcError {
    RpcError::new(e.code, e.message)
}

impl Control {
    pub(crate) fn live(core: Arc<SessionCore>, shared: Arc<Shared>) -> Arc<dyn Runtime> {
        Arc::new(Live {
            core,
            shared,
            manager: Default::default(),
            subscription: Default::default(),
        })
    }

    pub(crate) fn startup_environment(root: &Path) -> Arc<dyn Environment> {
        Arc::new(evidence::Native::new(root, None))
    }
}

impl Runtime for Live {
    fn sessions(&self) -> Option<&dyn SessionStarter> {
        Some(self)
    }
    fn environment(&self) -> Arc<dyn Environment> {
        Arc::new(evidence::Native::new(
            &self.shared.ctx.state_dir,
            Some((&self.core, &self.shared)),
        ))
    }
    fn maintenance_held(&self) -> bool {
        self.core.maintenance.lock().is_some()
    }
    fn stop_detached(&self, state: &Value) -> Result<()> {
        self.core.stop_detached(state).map_err(rpc)
    }
    fn owns(&self, id: &str) -> bool {
        self.core.registry().owns_process(id).unwrap_or(false)
    }
    fn validate_selection(&self, selection: &Value) -> Result<()> {
        self.manager.validate(selection)
    }
    fn legacy_probe(&self, _: &Value, record: &Value) -> MethodResult {
        probe_legacy_retirement(record)
    }
}

impl Live {
    fn checked(&self, who: &Value) -> MethodResult {
        self.get(text(&who["sessionId"]))?
            .filter(|r| r["generation"] == who["generation"])
            .ok_or_else(|| code("STRIGOI_STALE_INCARNATION"))
    }

    fn control(&self) -> Result<Arc<Control>> {
        self.shared
            .coordination
            .feed
            .get()
            .and_then(Weak::upgrade)
            .and_then(|feed| feed.resident.get()?.upgrade())
            .ok_or_else(|| code("STRIGOI_REGISTRY_UNAVAILABLE"))
    }
}

impl SessionStarter for Live {
    fn foreground_activity(&self, who: &Value, expected: Option<&Value>) -> Option<Value> {
        let r = self.checked(who).ok()?;
        if r["provider"] != "codex" || r["executionState"] != "active" {
            return None;
        }
        let input = crate::runtime::contract::CaptureWorkerTurns {
            session_id: text(&who["sessionId"]).into(),
            provider: "codex".into(),
            cwd: r["cwd"].as_str()?.into(),
            created_at: r["createdAt"].as_str()?.into(),
            turn_number: 1,
            initial_instruction_id: r["initialInstructionId"].as_str().map(str::to_owned),
            codex_marker_required: Some(r["codexActorMarker"] == true),
            allow_fallback: Some(false),
            ..Default::default()
        };
        let obs = self.core.native_observation(&input).ok()?;
        let activity = foreground::native_activity(&obs, &r["createdAt"], expected, || {
            self.shared
                .transcript
                .lock()
                .read_completion_ledger(&input.session_id)
                .ok()
        })?;
        let current = self.checked(who).ok()?;
        if current["generation"] != r["generation"]
            || current["executionState"] != "active"
            || current["provider"] != r["provider"]
            || !current["exitCode"].is_null()
        {
            return None;
        }
        Some(activity)
    }

    fn get(&self, id: &str) -> Result<Option<Value>> {
        match self.core.get(id) {
            Ok(r) => Ok(Some(r)),
            Err(e) if e.code == "SESSION_NOT_FOUND" => Ok(None),
            Err(e) => Err(rpc(e)),
        }
    }

    fn launch_outcome(&self, r: &LaunchReservation, generation: u64) -> LaunchOutcome {
        self.core.launch_outcome(r, generation)
    }

    fn modal_open(&self, who: &Value) -> Result<bool> {
        self.checked(who)?;
        let truth = self
            .core
            .worker_truth(text(&who["sessionId"]))
            .map_err(rpc)?;
        Ok(truth["modalOpen"] == true)
    }

    fn retired(&self, who: &Value) -> Result<bool> {
        futures::executor::block_on(
            self.core
                .resident_retirement(text(&who["sessionId"]), num(&who["generation"])),
        )
        .map_err(rpc)
    }

    fn boundary(&self, who: &Value) -> Result<Boundary> {
        let id = text(&who["sessionId"]);
        let busy = || {
            self.get(id).map(|row| {
                row.is_none_or(|r| {
                    r["generation"] != who["generation"] || r["attachmentState"] == "controlled"
                })
            })
        };
        if busy()? {
            return Ok(Boundary::Busy);
        }
        let ready = futures::executor::block_on(self.core.registry().ready_for_instruction(id))
            .map_err(rpc)?;
        if busy()? {
            return Ok(Boundary::Busy);
        }
        let truth = self.core.worker_truth(id).map_err(rpc)?;
        Ok(if truth["modalOpen"] == true {
            Boundary::Modal
        } else if ready && truth["state"] == "idle" {
            Boundary::Safe
        } else {
            Boundary::Busy
        })
    }

    fn prepare_resident(&self, selection: &Value) -> MethodResult {
        self.manager.prepare(selection, &self.shared.ctx.state_dir)
    }

    fn start(
        &self,
        request: Value,
        reservation: LaunchReservation,
        record: &dyn Fn(u64) -> Result<()>,
        activate: &Activation<'_>,
    ) -> Result<()> {
        let current = self.control()?.read()?;
        activation::start(
            &self.core,
            request,
            reservation,
            &current["transition"]["successor"],
            record,
            activate,
        )
    }

    fn stop(&self, who: &Value) -> Result<()> {
        self.checked(who)?;
        futures::executor::block_on(self.core.stop_resident(text(&who["sessionId"]))).map_err(rpc)
    }

    fn observe(&self, binding: &Value, session: &Value) -> Result<()> {
        let control = self.control()?;
        control.feed()?.binding_changed(binding, false)?;
        crate::methods::leases::workers::watch::resident_session(
            self.shared.clone(),
            &self.core,
            binding,
            session,
        )
        .map(drop)
    }

    fn submit(
        &self,
        who: &Value,
        id: &str,
        prompt: String,
        activate: &Activation<'_>,
    ) -> Result<bool> {
        self.checked(who)?;
        activation::submit(self, who, id, prompt, activate)
    }

    // recover_workers: the trait default (rt-agents) recovers the sealed inventory.

    fn subscribe(&self, wake: Arc<dyn Fn(&str) + Send + Sync>) -> Box<dyn FnOnce() + Send> {
        // SessionUpdateBus snapshots listeners under its lock, then releases
        // it. The listener only schedules a tracked, coalescing lifecycle pass.
        let guard = self
            .core
            .registry()
            .bus
            .subscribe(move |event| match event {
                SessionUpdate::Session(id)
                | SessionUpdate::DeliveryBoundary(id)
                | SessionUpdate::ControllerReleased(id) => wake(id),
                SessionUpdate::InstructionState(update) => wake(&update.session_id),
            });
        let owner = Arc::new(());
        *self.subscription.lock() = Arc::downgrade(&owner);
        Box::new(move || drop((owner, guard)))
    }
}
