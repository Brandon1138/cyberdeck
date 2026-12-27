use super::plan::{resolved, selection};
use super::*;
use std::sync::atomic::AtomicU8;

#[derive(Default)]
pub(super) struct Admission {
    pending: usize,
    outcomes: HashMap<String, Evidence>,
}
struct Evidence {
    transition: String,
    phase: Arc<AtomicU8>,
    handle: Option<Weak<dyn SessionRuntime>>,
    exit: Option<Subscription>,
    claimed: bool,
    error: Option<Error>,
}
const PREPARING: u8 = 0;
const UNCERTAIN: u8 = 1;
const FAILED: u8 = 2;
const READY: u8 = 3;

struct Pending<'a>(&'a SessionCore, bool);
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.admission.lock().pending -= 1
        }
    }
}

fn active_parent(core: &SessionCore, record: &Value) -> Result<Option<Value>> {
    let Some(parent) = record["parentSessionId"].as_str() else {
        return Ok(None);
    };
    let parent_session = core.registry().session(parent)?;
    let r = parent_session.lock();
    if r.record["executionState"] != "active" || r.stop_requested {
        return Err(Error::new(
            "PARENT_SESSION_NOT_ACTIVE",
            format!("Parent session {parent} is not active"),
        ));
    }
    Ok(Some(r.record.clone()))
}

struct Hooks<'a> {
    core: &'a SessionCore,
    prompt: Option<&'a str>,
    deferred: bool,
    inner: &'a dyn LaunchHooks,
    phase: Arc<AtomicU8>,
    reservation: Option<&'a LaunchReservation>,
}
impl Hooks<'_> {
    async fn prompt(&self, record: &Value) -> Result<()> {
        if let Some(prompt) = self.prompt {
            let mut data = json!({"initial":true});
            let source = if let Some(id) = record.get("initialInstructionId") {
                data["instructionId"] = id.clone();
                data["expectedTurn"] = 1.into();
                "orchestrator"
            } else {
                "human"
            };
            self.core
                .registry()
                .transcript(text(&record["id"]), "prompt", source, prompt, data)
                .await?;
        }
        Ok(())
    }
}
impl LaunchHooks for Hooks<'_> {
    fn phase(&self, phase: &'static str) {
        if phase == "spawn" {
            self.phase.store(UNCERTAIN, Ordering::Release)
        }
        self.inner.phase(phase)
    }
    fn acquire(&self) -> Task<'_, Box<dyn Send>> {
        self.inner.acquire()
    }
    fn reserved_host(
        &self,
        spec: &ProviderLaunchSpec,
        limit: usize,
    ) -> Option<Task<'_, RuntimeHandle>> {
        self.reservation?;
        self.inner.reserved_host(spec, limit)
    }
    fn creation_failed(&self) {
        self.phase.store(FAILED, Ordering::Release);
        self.inner.creation_failed()
    }
    fn before_spawn<'a>(&'a self, record: &'a Value) -> Task<'a> {
        Box::pin(async move {
            if let Some(res) = self.reservation {
                self.core.validate_reservation(res).await?
            }
            self.inner.before_spawn(record).await?;
            if self.reservation.is_some() || record.get("initialInstructionId").is_some() {
                self.core
                    .registry()
                    .effects
                    .apply(Effect::Persist(record.clone()))
                    .await?;
            }
            active_parent(self.core, record)?;
            if !self.deferred {
                self.prompt(record).await?
            }
            active_parent(self.core, record)?;
            Ok(())
        })
    }
}

impl SessionCore {
    async fn validate_reservation(&self, res: &LaunchReservation) -> Result<()> {
        let core = self.owner();
        let res = res.clone();
        blocking(move || {
            let state = core.writers.evidence.read().map_err(store_err)?;
            let t = &state["transition"];
            if core.closing.load(Ordering::Acquire)
                || state["desired"] != "enabled"
                || t["id"] != res.transition_id
                || t["phase"] != "launching"
                || t["successor"]["sessionId"] != res.session_id
                || (state.get("activeBinding").is_some()
                    && (t.get("retirementConfirmedAt").is_none()
                        || t["predecessor"]["sessionId"] != state["activeBinding"]["sessionId"]))
                || state.get("hold").is_some()
            {
                return Err(internal("STRIGOI_RESERVATION_UNAUTHORIZED"));
            }
            Ok(())
        })
        .await
    }
    pub(super) fn outcome(&self, res: &LaunchReservation, generation: u64) -> LaunchOutcome {
        let state = self.admission.lock();
        if let Some(e) = state.outcomes.get(&res.session_id)
            && generation == 1
            && e.transition == res.transition_id
        {
            if e.phase.load(Ordering::Acquire) == FAILED {
                return LaunchOutcome::Failed(
                    e.error
                        .clone()
                        .unwrap_or_else(|| internal("Launch terminated")),
                );
            }
            if let Some(handle) = &e.handle
                && let Ok(session) = self.registry().session(&res.session_id)
            {
                let r = session.lock();
                if r.record["generation"] == generation && !r.record["exitCode"].is_null() {
                    return LaunchOutcome::Failed(internal("Launch terminated"));
                }
                if e.phase.load(Ordering::Acquire) == READY
                    && r.active()
                    && !r.stop_requested
                    && r.record["generation"] == generation
                    && r.handle
                        .as_ref()
                        .is_some_and(|h| handle.ptr_eq(&Arc::downgrade(h)))
                {
                    return LaunchOutcome::Owned(r.record.clone());
                }
            }
        }
        LaunchOutcome::Unresolved
    }
    fn admit(&self, record: &Value) -> Result<Pending<'_>> {
        let mut state = self.admission.lock();
        let parent = active_parent(self, record)?;
        let worker = record["kind"] != "orchestrator";
        let count = self.registry().active_worker_count() + state.pending;
        if worker
            && let Some(limit) = self.ceiling
            && count as u64 >= limit
        {
            return Err(Error::new(
                "MAX_CONCURRENT_WORKERS",
                format!("Worker limit reached: {count} active / {limit} allowed"),
            ));
        }
        if let Some(parent) = parent
            && let Some(grand) = parent["parentSessionId"].as_str()
            && self.registry().session(grand).is_ok()
        {
            return Err(Error::new("MAX_DELEGATION_DEPTH", "MAX_DELEGATION_DEPTH"));
        }
        state.pending += usize::from(worker);
        Ok(Pending(self, worker))
    }

    pub(super) async fn start_validated(
        &self,
        request: Value,
        prompt: Option<String>,
        instruction: Option<String>,
        reservation: Option<LaunchReservation>,
        hooks: Option<Arc<dyn LaunchHooks>>,
    ) -> Result<Value> {
        let _owned = self.operations.read().await;
        if self.closing.load(Ordering::Acquire) {
            return Err(internal("Broker is shutting down"));
        }
        self.check_maintenance()?;
        let phase = Arc::new(AtomicU8::new(PREPARING));
        let id = if let Some(res) = &reservation {
            if request["kind"] != "orchestrator"
                || request["provider"] != "codex"
                || prompt.is_some()
                || instruction.is_some()
                || hooks.is_none()
                || !crate::projection::sessions::valid_uuid(&res.session_id)
            {
                return Err(internal("STRIGOI_RESERVATION_UNAUTHORIZED"));
            }
            let validation = self.validate_reservation(res).await;
            let mut state = self.admission.lock();
            if state
                .outcomes
                .get(&res.session_id)
                .is_some_and(|e| e.claimed)
                || self.registry().session(&res.session_id).is_ok()
            {
                validation?;
                return Err(internal("STRIGOI_RESERVATION_ALREADY_CLAIMED"));
            }
            if validation.is_err() {
                phase.store(FAILED, Ordering::Release)
            }
            state.outcomes.insert(
                res.session_id.clone(),
                Evidence {
                    transition: res.transition_id.clone(),
                    phase: phase.clone(),
                    handle: None,
                    exit: None,
                    claimed: validation.is_ok(),
                    error: validation.clone().err(),
                },
            );
            validation?;
            res.session_id.clone()
        } else {
            Uuid::new_v4().to_string()
        };
        let launch = Hooks {
            core: self,
            prompt: prompt.as_deref(),
            deferred: false,
            inner: hooks.as_deref().unwrap_or(&()),
            phase: phase.clone(),
            reservation: reservation.as_ref(),
        };
        let result = self.attempt(request, &id, instruction, launch).await;
        if reservation.is_some()
            && let Some(e) = self.admission.lock().outcomes.get_mut(&id)
        {
            if let Err(error) = &result {
                e.error = Some(error.clone());
                let _ =
                    phase.compare_exchange(PREPARING, FAILED, Ordering::AcqRel, Ordering::Acquire);
            } else {
                let _ =
                    phase.compare_exchange(UNCERTAIN, READY, Ordering::AcqRel, Ordering::Acquire);
            }
        }
        result
    }

    async fn attempt(
        &self,
        mut draft: Value,
        id: &str,
        instruction: Option<String>,
        mut hooks: Hooks<'_>,
    ) -> Result<Value> {
        selection(&mut draft, &self.config["workerExecution"])?;
        let adapter = self.registry().adapter(text(&draft["provider"]))?;
        adapter.validate_sandbox(&draft)?;
        let mut draft = blocking(move || {
            workspace::verify(&draft)?;
            Ok(draft)
        })
        .await?;
        let mut pending = self.admit(&draft)?;
        let at = now();
        let scout = draft["profile"] == "scout";
        let state = if scout {
            Some(self.init_scout(id, &draft).await?)
        } else {
            None
        };
        let provisioned = workspace::provision(self, &mut draft, id).await?;
        let _vouch = draft["parentSessionId"]
            .as_str()
            .and_then(|agent| self.vouch(agent, text(&draft["cwd"])));
        if draft.get("kind").is_none() {
            draft["kind"] = "worker".into()
        }
        for (k,v) in json!({"id":id,"generation":1,"createdAt":at,"updatedAt":at,"executionState":"starting",
            "attachmentState":"detached","pid":0,"exitCode":null,"childIds":[],"meaningfulUpdatedAt":at}).as_object().expect("draft"){
            draft[k]=v.clone()
        }
        if let Some(instruction) = instruction {
            draft["initialInstructionId"] = instruction.into()
        }
        if let Some(state) = state {
            draft["effectiveState"] = scout::effective(&draft);
            draft["scout"] = state;
        }
        let mut phase = "prepare";
        let mut launch_record = None;
        let prepared = async {
            if scout {
                phase = "verify";
                draft["scout"]["workspaceStateHash"] =
                    self.workspaces.read(text(&draft["cwd"])).await?.into();
                phase = "prepare";
            }
            hooks.deferred = hooks.prompt.is_some() && adapter.defer_initial_prompt(&draft);
            let (plan, prompt) = self
                .plan(&adapter, &mut draft, hooks.prompt, hooks.deferred, false)
                .await?;
            launch_record = Some(resolved(&plan, false));
            let handle = self
                .assembly()
                .spawn_prepared_launch(adapter.as_ref(), &mut draft, plan, &hooks)
                .await?;
            Ok::<_, Error>((adapter, prompt, handle))
        }
        .await;
        let (adapter, prompt, handle) = match prepared {
            Ok(v) => v,
            Err(e) => {
                drop(pending);
                if provisioned {
                    workspace::discard(&draft).await
                }
                if scout {
                    if hooks.phase.load(Ordering::Acquire) != PREPARING {
                        phase = "spawn"
                    }
                    self.assembly
                        .preserve_failed_scout_launch(draft, phase, &e.message, launch_record)
                        .await?;
                    return Err(scout::failure(id, &e.message));
                }
                return Err(e);
            }
        };
        if hooks.reservation.is_some() {
            // Keep the reservation observer separate from adoption. Failed
            // initialization detaches the ordinary observer before killing.
            let phase = hooks.phase.clone();
            let owner = Arc::downgrade(&self.owner());
            let key = id.to_owned();
            let (_, exit) = handle.subscribe(Arc::new(move |event| {
                if matches!(event, RuntimeEvent::Exit(_)) {
                    phase.store(FAILED, Ordering::Release);
                    if let Some(core) = owner.upgrade() {
                        core.registry()
                            .bus
                            .notify(SessionUpdate::Session(key.clone()));
                    }
                }
            }));
            if let Some(e) = self.admission.lock().outcomes.get_mut(id) {
                e.handle = Some(Arc::downgrade(&handle));
                e.exit = Some(exit);
            }
        }
        draft["pid"] = handle.pid().into();
        if draft["executor"] != "orbstack-container"
            && handle.recovery_process_group() == Some(handle.pid())
        {
            draft["recoveryProcessGroup"] = handle.pid().into()
        }
        draft["executionState"] = "active".into();
        draft["updatedAt"] = now().into();
        draft["launchRecord"] = launch_record.expect("prepared launch");
        draft["launchRecord"]["resolvedAt"] = now().into();
        let inserted = {
            let mut gate = self.admission.lock();
            let result = self.registry().insert(draft.clone(), true);
            if pending.1 {
                gate.pending -= 1;
                pending.1 = false;
            }
            result
        };
        let session = match inserted {
            Ok(session) => session,
            Err(e) => {
                let _ = handle.kill(None);
                return Err(e);
            }
        };
        drop(pending);
        session.lock().suppress_turns = true;
        self.registry().adopt(id, handle.clone())?;
        let mut reason = "initialization-failed";
        let initialized = async {
            if scout {
                self.assembly.register_session(&session).await?
            }
            adapter.initialize_session(&draft, handle.as_ref()).await?;
            if !scout {
                let r = session.lock();
                if r.record["executionState"] != "active" {
                    return Err(Error::new(
                        "SESSION_NOT_ACTIVE",
                        r.latest_result
                            .as_deref()
                            .unwrap_or("Provider session exited during initialization"),
                    ));
                }
            }
            self.registry()
                .finish_initialization(id, hooks.prompt.is_some())?;
            if hooks.deferred
                && let Some(prompt) = prompt
            {
                hooks.prompt(&draft).await?;
                active_parent(self, &draft)?;
                adapter
                    .submit_input_to_terminal(&prompt, &draft, handle.as_ref())
                    .await?;
            }
            if scout {
                self.arm_scout(&session)
            } else {
                reason = "launch-failed";
                self.assembly.register_session(&session).await?;
                self.begin_turns(&session, hooks.prompt.is_some());
            }
            Ok(())
        }
        .await;
        if let Err(e) = initialized {
            if scout {
                self.fail_scout(&session, &e.message).await?;
                return Err(scout::failure(id, &e.message));
            }
            self.forget(id);
            let _ = handle.kill(None);
            let _ = self
                .registry()
                .cleanup_launch_artifacts(&draft, reason)
                .await;
            return Err(e);
        }
        self.registry().update(id);
        Ok(session.lock().record.clone())
    }
}
