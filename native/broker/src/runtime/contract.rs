//! Object-safe ports shared by the runtime tracks. See RUNTIME-CONTRACT.md.
use bytes::Bytes;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use nix::sys::signal::Signal;
use serde::Serialize;
use serde_json::Value;
use std::{path::PathBuf, sync::Arc, time::Duration};

pub use super::assembly::{Activation, LaunchHooks, SessionRuntimeAssembly};
pub use super::bus::{PREVIEW_STORAGE_LIMIT, SESSION_UPDATE_FLUSH_MS, SessionUpdateBus};
pub use super::input::{
    Instruction, InstructionAdmission, InstructionDelivery, InstructionTurnTarget,
};
pub use super::registry::{
    Effect, LiveRegistry, LiveSession, RuntimeSession, SessionEffects, Stage,
};
pub use super::terminal::{InputScreen, ReplayDigest};
pub type SessionRecord = Value;
pub type Result<T> = std::result::Result<T, RegistryError>;
pub type Task<'a, T = ()> = BoxFuture<'a, Result<T>>;
pub type RegistryHandle = Arc<LiveRegistry>;
pub type RuntimeHandle = Arc<dyn SessionRuntime>;
pub type Sink = Arc<dyn Fn(RuntimeEvent) + Send + Sync>;

#[derive(Debug, thiserror::Error, Clone)]
#[error("{message}")]
pub struct RegistryError {
    pub code: &'static str,
    pub message: String,
    pub session_id: Option<String>,
    /// Only true when controller exclusion proves no instruction was rendered.
    pub instruction_refused: bool,
}
impl RegistryError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            session_id: None,
            instruction_refused: false,
        }
    }
    pub fn for_session(mut self, id: &str) -> Self {
        self.session_id = Some(id.into());
        self
    }
}
impl From<std::io::Error> for RegistryError {
    fn from(error: std::io::Error) -> Self {
        Self::new("RUNTIME_ERROR", error.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Pty,
    Pipe,
}

/// Final environment only. Undefined entries are omitted. Never log plans or persist raw argv.
#[derive(Clone, Default)]
pub struct ProviderLaunchSpec {
    pub executable: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: IndexMap<String, String>,
    pub transport: Transport,
    pub sensitive_arg_indexes: Vec<usize>,
}
#[derive(Clone)]
pub struct LaunchFile {
    pub path: PathBuf,
    pub body: Bytes,
    pub mode: u32,
}
#[derive(Clone, Default)]
pub struct LaunchPlan {
    pub launch: ProviderLaunchSpec,
    pub files: Vec<LaunchFile>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessExit {
    pub exit_code: i32,
    pub signal: Option<i32>,
}
#[derive(Clone, Debug)]
pub enum RuntimeEvent {
    Output(Bytes),
    Exit(ProcessExit),
    Failed(RegistryError),
}
/// Drop to unsubscribe. Listeners run synchronously and must never block on a client.
#[must_use]
pub struct Subscription(Option<Box<dyn FnOnce() + Send + Sync>>);
impl Subscription {
    pub fn new(cancel: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(cancel)))
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel();
        }
    }
}
pub trait ProviderSessionTerminal: Send + Sync {
    fn snapshot(&self) -> Bytes;
    fn write(&self, data: Bytes) -> Result<()>;
    fn wait(&self, ms: u64) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
    }
}
pub trait SessionRuntime: ProviderSessionTerminal {
    fn pid(&self) -> u32;
    /// Only the reserved resident proxy can surrender its authenticated transport.
    fn release_resident(&self, _request: uuid::Uuid) -> Result<()> {
        Err(RegistryError::new(
            "STRIGOI_UNSUPPORTED",
            "Runtime is broker-local",
        ))
    }
    fn connected(&self) -> bool {
        true
    }
    fn resident_supervisor(&self) -> Option<u32> {
        None
    }
    fn recovery_process_group(&self) -> Option<u32> {
        None
    }
    fn resize(&self, cols: u16, rows: u16) -> Result<()>;
    fn kill(&self, signal: Option<Signal>) -> Result<()>;
    /// Atomically register and return pre-subscription replay. Future events may arrive immediately.
    fn subscribe(&self, sink: Sink) -> (Bytes, Subscription);
}
pub trait SessionRuntimeAdapter: Send + Sync {
    fn create<'a>(
        &'a self,
        spec: &'a ProviderLaunchSpec,
        replay_bytes: usize,
    ) -> Task<'a, RuntimeHandle>;
}
pub trait ProviderSessionAdapter: Send + Sync {
    fn id(&self) -> &str;
    fn build_launch_spec(
        &self,
        record: &SessionRecord,
        initial_prompt: Option<&str>,
    ) -> Result<LaunchPlan>;
    fn build_resume_spec(&self, record: &SessionRecord) -> Result<LaunchPlan>;
    /// Synchronous on a blocking worker. Codex preflight can update the actor
    /// marker on the isolated draft as well as the final executable and argv.
    fn build_draft(
        &self,
        record: &mut SessionRecord,
        prompt: Option<&str>,
        resume: bool,
    ) -> Result<LaunchPlan> {
        if resume {
            self.build_resume_spec(record)
        } else {
            self.build_launch_spec(record, prompt)
        }
    }
    fn prepare_launch<'a>(&'a self, _record: &'a SessionRecord, _plan: &'a LaunchPlan) -> Task<'a> {
        Box::pin(async { Ok(()) })
    }
    fn cleanup_launch<'a>(&'a self, _record: &'a SessionRecord) -> Task<'a> {
        Box::pin(async { Ok(()) })
    }
    /// Reject unsupported boundaries before provisioning or retiring an old generation.
    fn validate_sandbox(&self, _record: &SessionRecord) -> Result<()> {
        Ok(())
    }
    /// Observe the fresh process before publishing either a start or a resume.
    fn verify_launch<'a>(&'a self, _terminal: &'a dyn ProviderSessionTerminal) -> Task<'a> {
        Box::pin(async { Ok(()) })
    }
    fn defer_initial_prompt(&self, _record: &SessionRecord) -> bool {
        false
    }
    fn initialize_session<'a>(
        &'a self,
        _record: &'a SessionRecord,
        _terminal: &'a dyn ProviderSessionTerminal,
    ) -> Task<'a> {
        Box::pin(async { Ok(()) })
    }
    fn submit_input(&self, message: &str, _record: &SessionRecord) -> Result<Bytes> {
        Ok(super::input::encode_prompt(self.id(), message))
    }
    fn submit_key(&self) -> Bytes {
        super::input::submit_key(self.id())
    }
    fn submit_input_to_terminal<'a>(
        &'a self,
        message: &'a str,
        record: &'a SessionRecord,
        terminal: &'a dyn ProviderSessionTerminal,
    ) -> Task<'a> {
        Box::pin(async move {
            if self.id() == "cursor" {
                terminal.write(Bytes::from(crate::jsjson::node_utf8(message).into_owned()))?;
                terminal.write(Bytes::from_static(b"\r"))?;
                terminal.wait(1_000).await;
                terminal.write(Bytes::from_static(b"\r"))
            } else {
                terminal.write(self.submit_input(message, record)?)
            }
        })
    }
}
/// The mutable record is a detached launch draft. Publish its execution reference
/// after each durable preparation step, before invoking the one-shot activation.
pub trait Executor: Send + Sync {
    fn start<'a>(
        &'a self,
        record: &'a mut SessionRecord,
        launch: ProviderLaunchSpec,
        replay_bytes: usize,
        activate: Activation<'a>,
    ) -> Task<'a, RuntimeHandle>;
    fn cancel_start(&self, _id: &str) -> bool {
        false
    }
    fn retire<'a>(&'a self, _id: &'a str) -> Task<'a> {
        Box::pin(async { Ok(()) })
    }
}
pub struct ExecutionLaunchInput {
    pub record: SessionRecord,
    pub request: Value,
    pub identity: Value,
    pub launch: ProviderLaunchSpec,
    pub signal: tokio_util::sync::CancellationToken,
}
pub struct PreparedExecution {
    pub reference: Value,
    pub launch: ProviderLaunchSpec,
}
pub struct CollectedExecution {
    pub manifest_ref: String,
    pub complete: bool,
}
pub trait WorkerExecutionPort: Send + Sync {
    /// Apply a host exit before inspecting it, even if a late subscriber won
    /// the scheduling race. Guest transports still require backend inspection.
    fn runtime_exited(&self, _reference: &Value) {}
    fn prepare(&self, input: ExecutionLaunchInput) -> Task<'_, PreparedExecution>;
    fn start(&self, prepared: PreparedExecution, replay_bytes: usize) -> Task<'_, RuntimeHandle>;
    fn inspect(&self, reference: Value) -> Task<'_, Value>;
    fn stop(&self, reference: Value, force: bool) -> Task<'_, Value>;
    fn collect(&self, reference: Value) -> Task<'_, CollectedExecution>;
    fn destroy(&self, reference: Value) -> Task<'_>;
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceProvisioningFacts {
    pub worktree_path: Option<PathBuf>,
    pub repository_path: Option<PathBuf>,
    pub branch: String,
    pub base_ref: String,
    pub base_commit: String,
    pub warnings: Vec<String>,
}
pub trait WorkspacePort: Send + Sync {
    fn validate_cwd<'a>(&'a self, cwd: &'a str) -> Task<'a>;
    fn workspace_state<'a>(&'a self, cwd: &'a str) -> Task<'a, String>;
    fn workspace_provisioned<'a>(
        &'a self,
        session_id: &'a str,
        facts: WorkspaceProvisioningFacts,
    ) -> Task<'a>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerBudgetObservation {
    pub generation: u64,
    pub canonical_turns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_count: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentMode {
    Control,
    Watch,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstructionStateUpdate {
    pub session_id: String,
    pub instruction_id: String,
    pub state: String,
    pub at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionUpdate {
    Session(String),
    ControllerReleased(String),
    DeliveryBoundary(String),
    InstructionState(InstructionStateUpdate),
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderTerminalActivity {
    Working,
    AwaitingInput,
    NeedsInput,
    #[default]
    Unknown,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerObservation {
    pub modal_open: bool,
    pub occupied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_ready: Option<bool>,
}
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct ProviderWorkCycle {
    pub id: u64,
    pub active: bool,
}
#[derive(Debug, Serialize)]
pub struct BoundedReplayTail<'a> {
    pub text: std::borrow::Cow<'a, str>,
    pub truncated: bool,
}
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureWorkerTurns {
    pub session_id: String,
    pub provider: String,
    pub cwd: String,
    pub created_at: String,
    pub turn_number: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_fallback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_instruction_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_marker_required: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_codex_bootstrap: Option<bool>,
}
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedWorkerTurn {
    pub provider_turn_id: String,
    pub provider_occurred_at: String,
    pub text: String,
    pub transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerTurnObservation {
    pub session_id: String,
    pub provider: String,
    pub turn_number: u64,
    pub turns: Vec<ObservedWorkerTurn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_source_available: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_source_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_source_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_fallback_allowed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_activity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_readiness: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_bootstrap: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_activity_evidence: Option<Value>,
}
pub trait TurnObservationPort: Send + Sync {
    fn observe_provider_turns(&self, input: CaptureWorkerTurns) -> Task<'_, WorkerTurnObservation>;
    fn refresh_native_readiness(
        &self,
        _input: CaptureWorkerTurns,
        _prior: WorkerTurnObservation,
    ) -> Task<'_, Option<WorkerTurnObservation>> {
        Box::pin(async { Ok(None) })
    }
    fn commit_provider_turns(&self, observation: WorkerTurnObservation) -> Task<'_, Vec<Value>>;
    fn read_completion_ledger<'a>(&'a self, session_id: &'a str) -> Task<'a, Value>;
}
pub use TurnObservationPort as WorkerTurnTranscriptPort;

#[derive(Clone, Debug)]
pub struct LaunchReservation {
    pub session_id: String,
    pub transition_id: String,
}
pub enum LaunchOutcome {
    Owned(SessionRecord),
    Failed(RegistryError),
    Unresolved,
}
pub trait SessionLookupPort: Send + Sync {
    fn get(&self, session_id: &str) -> Result<SessionRecord>;
}
pub trait SessionLifecyclePort: SessionLookupPort {
    fn launch_outcome(&self, reservation: &LaunchReservation, generation: u64) -> LaunchOutcome;
    fn start(
        &self,
        request: Value,
        prompt: Option<String>,
        instruction_id: Option<String>,
        reservation: Option<LaunchReservation>,
        hooks: Option<Arc<dyn LaunchHooks>>,
    ) -> Task<'_, SessionRecord>;
    fn resume<'a>(&'a self, id: &'a str) -> Task<'a, SessionRecord>;
    fn stop<'a>(&'a self, id: &'a str, force: bool) -> Task<'a>;
}
