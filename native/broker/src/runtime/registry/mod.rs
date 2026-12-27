//! Live state is owned per process generation. A handle is never reconstructed from a PID.
mod guarded;
mod io;
mod observer;
mod retire;
mod submit;
mod verify;
use super::{PtyReplayBuffer, ReplayDigest, SessionUpdateBus, contract::*, input::*, timestamp};
use bytes::Bytes;
use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Mutex as Serial, task::AbortHandle, time::Instant};

pub type LiveSession = Arc<Mutex<RuntimeSession>>;
pub type Adapter = Arc<dyn ProviderSessionAdapter>;
#[derive(Clone, Debug)]
pub enum Effect {
    Event(Value),
    Transcript(Value),
    Persist(Value),
    SweepRetention,
    DropClaudeBinding(String),
    DropCodexBinding(String),
    DropTurnLedger(String),
    DiscardScoutReports(String),
    Retire(Box<WorkerTurnObservation>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Capture,
    Restore,
    Reconcile,
    Drain,
    Terminal(ProcessExit),
    ScoutExit(ProcessExit),
    RecoverScout,
}
/// Stage callbacks may await,
/// and must compare epoch before applying any asynchronous result to a live session.
pub trait SessionEffects: Send + Sync {
    fn apply(&self, effect: Effect) -> Task<'_>;
    /// False means unsettled, or duplicate on ScoutExit. Retire only after durable commit.
    fn stage(&self, stage: Stage, session: LiveSession, epoch: u64) -> Task<'_, bool>;
    fn assert_may_consume(&self, _id: &str) -> Result<()> {
        Ok(())
    }
    /// Synchronous, under the session lock. Snapshot the handle lazily, only when needed.
    fn observe_output(&self, _runtime: &mut RuntimeSession, _data: &Bytes) {}
    fn resident_link_lost(&self, _id: &str) {}
    fn human_input(&self, _runtime: &mut RuntimeSession, _data: &Bytes) {}
    fn rendered(&self, _runtime: &mut RuntimeSession, _at: &str) {}
    fn release_budget(&self, _runtime: &mut RuntimeSession) {}
    fn freeze_screen_turns(&self, _runtime: &mut RuntimeSession) {}
    fn discard_screen_turns(&self, _runtime: &mut RuntimeSession) {}
    fn finish_finalization(&self, _runtime: &mut RuntimeSession) {}
    /// Recompute from the current screen. Never accept a descriptor supplied by an RPC.
    fn modal(&self, _runtime: &RuntimeSession) -> Option<Value> {
        None
    }
}
pub struct RuntimeSession {
    pub record: SessionRecord,
    pub handle: Option<RuntimeHandle>,
    pub replay: ReplayDigest,
    // Transport replay may include an output callback still waiting for this lock.
    // Keep the exact bytes published to clients at the registry's own boundary.
    published: PtyReplayBuffer,
    pub epoch: u64,
    pub revision: u64,
    pub stop_requested: bool,
    pub stop_requested_at: Option<String>,
    pub outcome_preserved: bool,
    pub terminal_finalizing: bool,
    /// Serialize lifecycle requests for the full resume, including publication.
    pub resuming: bool,
    /// Only the outgoing epoch is fenced against semantic output.
    pub(crate) outgoing: bool,
    pub(crate) suppress_turns: bool,
    pub deleting: bool,
    pub exit_tail: Arc<Serial<()>>,
    pub readiness: WorkerInputReadiness,
    pub composer: ComposerObservation,
    pub activity: ProviderTerminalActivity,
    pub native_activity: Option<ProviderTerminalActivity>,
    pub native_turn_settled: bool,
    pub gate: DeliveryGate,
    pub inputs: WorkerInputRetirement,
    pub completed_turns: u64,
    pub canonical_turns: u64,
    /// Once the write starts, even an uncertain IO or journal outcome must
    /// not allow another trust key into the same process.
    pub(crate) trust_answered: bool,
    pub reservation_floor: u64,
    pub turns_before_input: u64,
    pub restore_required: bool,
    pub latest_result: Option<String>,
    pub(crate) last_confirmed: Option<Value>,
    pub stall_since: Instant,
    pub launch_tail: Arc<Serial<()>>,
    pub recovery_failure: Option<String>,
    pub outcomes: IndexMap<u64, &'static str>,
    controller: Option<(String, Sink)>,
    watchers: IndexMap<String, Sink>,
    subscription: Option<Subscription>,
    attachment_tail: Arc<Serial<()>>,
    human_submissions: usize,
    last_operator: Instant,
    held_wake: Option<&'static str>,
    admitting: bool,
    contended: bool,
    pub(crate) delivery_held: bool,
    verifier: u64,
    verify_timer: Option<AbortHandle>,
    quiet_timer: Option<AbortHandle>,
    startup_timer: Option<AbortHandle>,
    retire_tail: Arc<Serial<()>>,
}
impl RuntimeSession {
    fn new(record: SessionRecord, capacity: usize, started: Instant) -> Self {
        Self {
            record,
            handle: None,
            replay: ReplayDigest::new(capacity),
            published: PtyReplayBuffer::new(capacity),
            epoch: 0,
            revision: 0,
            stop_requested: false,
            stop_requested_at: None,
            outcome_preserved: false,
            terminal_finalizing: false,
            resuming: false,
            outgoing: false,
            suppress_turns: false,
            deleting: false,
            exit_tail: Default::default(),
            readiness: WorkerInputReadiness::default(),
            composer: Default::default(),
            activity: Default::default(),
            native_activity: None,
            native_turn_settled: false,
            gate: Default::default(),
            inputs: Default::default(),
            completed_turns: 0,
            canonical_turns: 0,
            trust_answered: false,
            reservation_floor: 0,
            turns_before_input: 0,
            restore_required: false,
            latest_result: None,
            last_confirmed: None,
            stall_since: Instant::now(),
            launch_tail: Default::default(),
            recovery_failure: None,
            outcomes: IndexMap::new(),
            controller: None,
            watchers: IndexMap::new(),
            subscription: None,
            attachment_tail: Default::default(),
            human_submissions: 0,
            last_operator: started,
            held_wake: None,
            admitting: false,
            contended: false,
            delivery_held: false,
            verifier: 0,
            verify_timer: None,
            quiet_timer: None,
            startup_timer: None,
            retire_tail: Default::default(),
        }
    }
    pub fn id(&self) -> &str {
        self.record["id"].as_str().unwrap_or_default()
    }
    pub fn provider(&self) -> &str {
        self.record["provider"].as_str().unwrap_or_default()
    }
    pub fn controller(&self) -> Option<&str> {
        self.controller.as_ref().map(|(id, _)| id.as_str())
    }
    pub fn watcher_count(&self) -> usize {
        self.watchers.len()
    }
    /// Replay at the locked session revision. The transport can be one callback ahead.
    pub(crate) fn published_snapshot(&self) -> Bytes {
        if self.handle.is_some() {
            self.published.snapshot()
        } else {
            Bytes::new()
        }
    }
    pub fn headless(&self) -> bool {
        self.record["scout"]["transport"] == "headless-stream-json"
    }
    pub fn active(&self) -> bool {
        self.record["executionState"] == "active" && !self.terminal_finalizing
    }
    pub fn runtime(&self) -> Result<&RuntimeHandle> {
        self.handle.as_ref().ok_or_else(|| {
            RegistryError::new(
                "SESSION_NOT_ACTIVE",
                "Session runtime is not active; resume it before use",
            )
        })
    }
    pub fn is_current(&self, epoch: u64) -> bool {
        self.epoch == epoch && !self.inputs.cancelled
    }
    pub fn awaiting_input_ready(&self) -> bool {
        // A follow-up cannot restart the startup watchdog. Its current
        // input surface is checked separately, even after a native receipt.
        if self.claude_follow_up() {
            return false;
        }
        !self.readiness.observed_cursor_work
            && !self.headless()
            && self.readiness.pending()
            && (!self.native_turn_settled || self.delivery_held)
    }
    pub(crate) fn claude_follow_up(&self) -> bool {
        self.completed_turns > 0 && self.provider() == "claude" && !self.headless()
    }
    // The startup latch records that a prompt was once visible. It cannot
    // authorize a later Claude write after that surface has disappeared.
    // Use the same current observation for admission and worker truth.
    pub(crate) fn claude_prompt_gap(&self) -> Option<&'static str> {
        if !self.claude_follow_up() {
            return None;
        }
        if let Some(reason) = self.replay.input_projection_gap() {
            return Some(reason);
        }
        if self.composer.input_ready != Some(true) {
            return Some("The current screen has no recognized empty Claude composer.");
        }
        None
    }
    pub fn delivery_hold(&self) -> Option<&'static str> {
        let mut gate = self.gate.clone();
        gate.active = self.active();
        gate.modal =
            self.composer.modal_open || self.activity == ProviderTerminalActivity::NeedsInput;
        gate.occupied = self.composer.occupied;
        gate.launch = self
            .inputs
            .rendered
            .iter()
            .any(|e| self.record["initialInstructionId"] == e.target.instruction_id);
        gate.rendered = self
            .inputs
            .rendered
            .iter()
            .any(|e| e.state == "rendered" || self.record["executor"] == "orbstack-container");
        gate.activity = self.native_activity.unwrap_or(self.activity);
        gate.captured = gate.captured.max(self.completed_turns);
        gate.retiring = self.inputs.retiring;
        gate.retirement_failed = self.inputs.failed;
        gate.starting =
            self.suppress_turns || self.readiness.pending() || self.claude_prompt_gap().is_some();
        gate.hold()
    }
    pub fn refresh(&mut self) {
        if self.handle.is_none() || self.headless() {
            return;
        }
        let provider = self.record["provider"].as_str().unwrap_or_default();
        self.activity = self.replay.activity(provider);
        self.composer = self.replay.composer(provider, self.activity);
        self.readiness
            .observe(provider, self.activity, &self.composer);
        if !self.readiness.pending() {
            abort(&mut self.startup_timer)
        }
    }
    fn clear_wake(&mut self) {
        self.held_wake = None;
        abort(&mut self.quiet_timer);
    }
    fn cancel_timers(&mut self) {
        // The quiet timer may have been the only cause of a held wake. Carry
        // its release into the next material delivery boundary on exit/resume.
        self.delivery_held |= self.held_wake.is_some();
        self.clear_wake();
        self.verifier += 1;
        abort(&mut self.verify_timer);
        abort(&mut self.startup_timer);
    }
    fn listeners(&self) -> Vec<Sink> {
        self.controller
            .iter()
            .map(|(_, s)| s)
            .chain(self.watchers.values())
            .cloned()
            .collect()
    }
    fn attachment_state(&mut self) {
        self.record["attachmentState"] = if self.controller.is_some() {
            "controlled"
        } else if self.watchers.is_empty() {
            "detached"
        } else {
            "watched"
        }
        .into();
        self.record["updatedAt"] = timestamp().into()
    }
    fn boundary(&mut self) -> bool {
        if self.delivery_held && self.delivery_hold().is_none_or(delivery_hold_failed) {
            self.delivery_held = false;
            true
        } else {
            false
        }
    }
}
fn abort(timer: &mut Option<AbortHandle>) {
    if let Some(h) = timer.take() {
        h.abort()
    }
}
impl Drop for RuntimeSession {
    fn drop(&mut self) {
        self.cancel_timers()
    }
}

pub struct LiveRegistry {
    pub bus: SessionUpdateBus,
    sessions: RwLock<IndexMap<String, LiveSession>>,
    adapters: RwLock<IndexMap<String, Adapter>>,
    pub effects: Arc<dyn SessionEffects>,
    replay_bytes: usize,
    stall: Duration,
    started: Instant,
    _wake_updates: Subscription,
}
impl LiveRegistry {
    pub fn new(
        effects: Arc<dyn SessionEffects>,
        replay_bytes: usize,
        stall_seconds: u64,
    ) -> RegistryHandle {
        Arc::new_cyclic(|this: &std::sync::Weak<Self>| {
            let bus = SessionUpdateBus::default();
            let weak = this.clone();
            let updates = bus.subscribe(move |event| {
                if let SessionUpdate::Session(id) = event
                    && let Some(reg) = weak.upgrade()
                {
                    reg.check_wake(id)
                }
            });
            Self {
                bus,
                sessions: Default::default(),
                adapters: Default::default(),
                effects,
                replay_bytes,
                stall: Duration::from_secs(stall_seconds),
                started: Instant::now(),
                _wake_updates: updates,
            }
        })
    }
    pub fn register_adapter(&self, adapter: Adapter) {
        self.adapters.write().insert(adapter.id().into(), adapter);
    }
    pub fn adapter(&self, provider: &str) -> Result<Adapter> {
        self.adapters.read().get(provider).cloned().ok_or_else(|| {
            RegistryError::new(
                "PROVIDER_NOT_REGISTERED",
                format!("Provider {provider} is not registered for interactive sessions"),
            )
        })
    }
    pub fn replay_bytes_for(&self, record: &SessionRecord) -> usize {
        if record["profile"] == "scout" {
            self.replay_bytes.max(1024 * 1024)
        } else {
            self.replay_bytes
        }
    }
    pub fn insert(&self, record: SessionRecord, track_initial: bool) -> Result<LiveSession> {
        let id = record["id"]
            .as_str()
            .ok_or_else(|| RegistryError::new("SESSION_NOT_FOUND", "Session id is missing"))?
            .to_owned();
        let capacity = self.replay_bytes_for(&record);
        let mut runtime = RuntimeSession::new(record, capacity, self.started);
        let record = &runtime.record;
        let mut initial = None;
        if track_initial && let Some(instruction_id) = record["initialInstructionId"].as_str() {
            let at = record["updatedAt"].as_str().unwrap_or_default().to_owned();
            runtime
                .inputs
                .rendered
                .push(RenderedInstruction::restored(InstructionTurnTarget {
                    instruction_id: instruction_id.into(),
                    expected_turn: 1,
                    rendered_at: at.clone(),
                }));
            if runtime.active() {
                initial = Some(InstructionStateUpdate {
                    session_id: id.clone(),
                    instruction_id: instruction_id.into(),
                    state: "rendered".into(),
                    at,
                    turn: None,
                });
            }
        }
        let session = Arc::new(Mutex::new(runtime));
        {
            let mut sessions = self.sessions.write();
            if sessions.contains_key(&id) {
                return Err(RegistryError::new(
                    "SESSION_ALREADY_ACTIVE",
                    "Session is already active",
                ));
            }
            sessions.insert(id, session.clone());
        }
        if let Some(update) = initial {
            self.bus.notify(SessionUpdate::InstructionState(update));
        }
        Ok(session)
    }
    pub fn session(&self, id: &str) -> Result<LiveSession> {
        self.sessions.read().get(id).cloned().ok_or_else(|| {
            RegistryError::new("SESSION_NOT_FOUND", format!("Session {id} was not found"))
        })
    }
    pub fn remove(&self, id: &str) -> Option<LiveSession> {
        let session = self.sessions.write().shift_remove(id)?;
        {
            let mut r = session.lock();
            r.inputs.cancelled = true;
            r.subscription = None;
            r.epoch += 1;
            r.cancel_timers();
        }
        Some(session)
    }
    pub fn list(&self) -> Vec<SessionRecord> {
        let sessions = self.sessions.read().values().cloned().collect::<Vec<_>>();
        sessions
            .into_iter()
            .map(|s| s.lock().record.clone())
            .collect()
    }
    pub fn snapshot(&self, id: &str) -> Result<Bytes> {
        Ok(self.session(id)?.lock().published_snapshot())
    }
    pub fn owns_process(&self, id: &str) -> Result<bool> {
        Ok(self
            .session(id)?
            .lock()
            .handle
            .as_ref()
            .is_some_and(|handle| handle.connected()))
    }
    pub fn is_stop_requested(&self, id: &str) -> Result<bool> {
        Ok(self.session(id)?.lock().stop_requested)
    }
    pub fn stop_requested_at(&self, id: &str) -> Result<Option<String>> {
        Ok(self.session(id)?.lock().stop_requested_at.clone())
    }
    pub fn update(&self, id: &str) {
        let released = self
            .session(id)
            .is_ok_and(|session| session.lock().boundary());
        if released {
            self.delivery_boundary(id)
        }
        self.bus.notify(SessionUpdate::Session(id.into()));
    }
    fn delivery_boundary(&self, id: &str) {
        self.bus.notify(SessionUpdate::DeliveryBoundary(id.into()))
    }
    pub fn transitions(&self, updates: Vec<InstructionStateUpdate>) {
        for update in updates {
            self.bus.notify(SessionUpdate::InstructionState(update))
        }
    }
    pub async fn event(&self, id: &str, kind: &str, data: Value) -> Result<()> {
        let event = json!({
            "id": uuid::Uuid::new_v4().to_string(), "type": kind, "sessionId": id,
            "occurredAt": timestamp(), "data": data
        });
        self.effects.apply(Effect::Event(event)).await
    }
    pub async fn transcript(
        &self,
        id: &str,
        kind: &str,
        source: &str,
        text: &str,
        data: Value,
    ) -> Result<()> {
        self.effects
            .apply(Effect::Transcript(
                json!({"sessionId":id,"kind":kind,"source":source,"text":text,"data":data}),
            ))
            .await
    }
    pub async fn persist(&self, session: &LiveSession) -> Result<()> {
        let record = session.lock().record.clone();
        self.effects.apply(Effect::Persist(record)).await
    }
}
impl SessionLookupPort for LiveRegistry {
    fn get(&self, id: &str) -> Result<SessionRecord> {
        Ok(self.session(id)?.lock().record.clone())
    }
}
#[cfg(test)]
mod tests;
