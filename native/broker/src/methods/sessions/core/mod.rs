//! Writable composition root. The immutable/shadow registry never gets a
//! process owner, launch adapter, observer, or writer.
mod artifacts;
mod bridge;
mod card;
mod deletion;
mod digest;
mod effects;
mod engine;
mod generation;
mod launch;
mod lifecycle;
mod observation;
mod plan;
mod preview;
mod readiness;
mod resident;
mod scout;
mod stream;
#[cfg(test)]
mod tests;
mod transcript;
mod view;
mod wait;
pub mod wire;
mod workspace;

use super::{
    Model, Sessions, Writers,
    write::{now, text},
};
use crate::{
    BrokerError, jsjson,
    methods::notify::Feed,
    nvim,
    protocol::{MethodResult, RpcError},
    providers,
    runtime::contract::*,
    server::{MethodRegistry, writers},
    store::{self, SessionStore, StoreError},
};
use parking_lot::Mutex;
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::RwLock;
use uuid::Uuid;

type Error = RegistryError;
pub(super) fn rpc(e: Error) -> RpcError {
    RpcError::new(e.code, e.message)
}
fn internal(e: impl ToString) -> Error {
    Error::new("INTERNAL_ERROR", e.to_string())
}
fn store_err(e: StoreError) -> Error {
    Error::new(e.code(), e.to_string())
}
fn remove(v: &mut Value, key: &str) {
    if let Some(obj) = v.as_object_mut() {
        obj.shift_remove(key);
    }
}
fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Task<'static, T> {
    Box::pin(async move { writers::spawn(work).await.map_err(internal)? })
}

// The public Startup constructor is also used synchronously by the offline
// harness. Do not enter a nested Tokio runtime on a current-thread reactor.
fn complete<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    if tokio::runtime::Handle::try_current().is_ok() {
        futures::executor::block_on(future)
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(future)
    }
}

type BudgetGate = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;
type Modal = Arc<dyn Fn(&RuntimeSession) -> Option<Value> + Send + Sync>;
pub struct SessionCore {
    budget: OnceLock<BudgetGate>,
    modal: OnceLock<Modal>,
    scouts: Mutex<HashMap<String, Arc<scout::Supervisor>>>,
    updates: Mutex<view::Queue>,
    assembly: SessionRuntimeAssembly,
    writers: Arc<Writers>,
    sessions: Arc<Sessions>,
    config: Arc<jsjson::Document>,
    ceiling: Option<u64>,
    home: PathBuf,
    admission: Mutex<launch::Admission>,
    operations: RwLock<()>,
    closing: AtomicBool,
    pub(crate) resident_socket: PathBuf,
    pub(crate) maintenance: Mutex<Option<String>>,
    nvim: OnceLock<Arc<nvim::NvimBindingService>>,
    observer: Mutex<Option<Subscription>>,
    idle: tokio::sync::Notify,
    native: observation::Sources,
    workspaces: workspace::Captures,
    vouched: Arc<workspace::Vouched>,
    events: Mutex<()>,
    turns: Mutex<HashMap<String, Arc<engine::Engine>>>,
    execution: OnceLock<Arc<dyn Executor>>,
}

impl SessionCore {
    pub fn registry(&self) -> &RegistryHandle {
        &self.assembly.registry
    }
    fn model(&self) -> Model {
        Model {
            writers: Some(self.writers.clone()),
            ..Model::new(self.sessions.clone())
        }
    }
    fn root(&self) -> &Path {
        &self.sessions.shared.ctx.state_dir
    }
    pub fn nvim(&self) -> Option<Arc<nvim::NvimBindingService>> {
        if let Some(service) = self.nvim.get() {
            return Some(service.clone());
        }
        let handle = tokio::runtime::Handle::try_current().ok()?;
        Some(
            self.nvim
                .get_or_init(|| {
                    let service = Arc::new(nvim::NvimBindingService::new(
                        self.registry().clone(),
                        Arc::new(crate::tmux::SystemExecutor),
                        handle,
                    ));
                    service.start();
                    service
                })
                .clone(),
        )
    }
    pub fn install_budget_gate(&self, gate: BudgetGate) -> bool {
        self.budget.set(gate).is_ok()
    }
    pub fn install_modal(&self, modal: Modal) -> bool {
        self.modal.set(modal).is_ok()
    }
    pub fn install_executor(&self, executor: Arc<dyn Executor>) -> bool {
        self.execution.set(executor).is_ok()
    }
    fn assembly(&self) -> SessionRuntimeAssembly {
        SessionRuntimeAssembly {
            registry: self.registry().clone(),
            factory: self.assembly.factory.clone(),
            turns: self.assembly.turns.clone(),
            executions: self.execution.get().cloned(),
        }
    }
    fn new(
        sessions: Arc<Sessions>,
        writers: Arc<Writers>,
        ceiling: Option<u64>,
        resident_socket: PathBuf,
    ) -> Result<Arc<Self>> {
        let config = sessions.shared.config().map_err(store_err)?;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| sessions.shared.ctx.state_dir.clone());
        let core = Arc::new_cyclic(|weak| {
            let effects = Arc::new(effects::Effects(weak.clone()));
            let reg = LiveRegistry::new(
                effects.clone(),
                config["replayBytes"].as_u64().unwrap_or(128 * 1024) as usize,
                config["workerStallSeconds"].as_u64().unwrap_or(60),
            );
            let mut assembly = SessionRuntimeAssembly::host(reg);
            assembly.turns = Some(effects);
            Self {
                assembly,
                writers,
                sessions,
                config,
                ceiling,
                home,
                budget: Default::default(),
                modal: Default::default(),
                scouts: Default::default(),
                updates: Default::default(),
                admission: Default::default(),
                operations: Default::default(),
                closing: AtomicBool::new(false),
                resident_socket,
                maintenance: Default::default(),
                nvim: OnceLock::new(),
                observer: Default::default(),
                idle: Default::default(),
                native: Default::default(),
                workspaces: Default::default(),
                vouched: Default::default(),
                events: Default::default(),
                turns: Default::default(),
                execution: OnceLock::new(),
            }
        });
        let root = core.root().to_path_buf();
        let vouched = core.vouched.clone();
        #[cfg(test)]
        let _ = core
            .native
            .roots
            .set((root.join("projects"), root.join("codex")));
        providers::register_providers(
            core.registry(),
            core.root(),
            &core.home,
            Arc::new(move |cwd| vouched.allows(cwd) || workspace::granted(&root, cwd)),
        )?;
        let _ = core.writers.core.set(Arc::downgrade(&core));
        Ok(core)
    }
    fn owner(&self) -> Arc<Self> {
        self.writers.live().expect("session owner in scope")
    }
    fn feed(&self) -> Option<&Arc<Feed>> {
        self.writers.feed.as_ref()
    }

    async fn dispatch(&self, method: &'static str, params: Box<RawValue>) -> MethodResult {
        if matches!(method, "session.start" | "session.startWithPrompt") {
            let (request, prompt) = super::blocking(move || {
                let mut input =
                    super::start_params::parse(&params, method == "session.startWithPrompt")?;
                let prompt = input
                    .as_object_mut()
                    .and_then(|v| v.shift_remove("initialPrompt"))
                    .and_then(|p| p.as_str().map(str::to_owned));
                if input["kind"] != "orchestrator" && input.get("workerMode").is_none() {
                    input["workerMode"] = "normal".into()
                }
                // Registry.start validates a second time after the worker mode default.
                Ok((super::start_params::parse(&input, false)?, prompt))
            })
            .await?;
            return self
                .start_validated(request, prompt, None, None, None)
                .await
                .map_err(rpc);
        }
        let id = super::blocking(move || Ok(super::Schema::Session.parse(&params)?.id)).await?;
        match method {
            "session.stop" => self.stop_tree(&id).await.map_err(rpc),
            "session.stopOne" => self
                .stop(&id, false)
                .await
                .map(|_| json!({"stopped":true}))
                .map_err(rpc),
            "session.resume" => self.resume(&id).await.map_err(rpc),
            _ => unreachable!(),
        }
    }
}

pub(crate) fn register(
    registry: &mut MethodRegistry,
    sessions: Arc<Sessions>,
    catalog: SessionStore,
    records: Vec<Value>,
    ceiling: Option<u64>,
    resident_socket: PathBuf,
) -> std::result::Result<(), BrokerError> {
    let bridge = Arc::new(bridge::LiveFeed::default());
    let feed = crate::methods::agents::register_runtime(
        registry,
        sessions.shared.ctx.clone(),
        Some(bridge.clone()),
    );
    registry.feed = Some(feed.clone());
    let writers = Arc::new(Writers::new(catalog, Some(feed)));
    let core = SessionCore::new(sessions.clone(), writers.clone(), ceiling, resident_socket)
        .map_err(std::io::Error::other)?;
    let resident = core.recover_resident();
    complete(
        core.assembly
            .recover_preserving(records, resident.as_deref()),
    )
    .map_err(std::io::Error::other)?;
    let _ = bridge.owner.set(Arc::downgrade(&core));
    core.observe();
    core.nvim();
    registry.session_core = Some(core.clone());
    super::install(
        registry,
        sessions.shared.clone(),
        tokio::sync::OnceCell::new_with(Some(sessions)),
        Some(writers),
        |method| !crate::methods::activity::READ_METHODS.contains(&method),
    );
    for name in [
        "session.start",
        "session.startWithPrompt",
        "session.stop",
        "session.stopOne",
        "session.resume",
    ] {
        let core = core.clone();
        registry.register(name, move |_, params: Box<RawValue>| {
            let core = core.clone();
            async move {
                // An accepted launch/stop belongs to the broker even if the
                // client vanishes while the provider or durable writer runs.
                tokio::spawn(async move { core.dispatch(name, params).await })
                    .await
                    .map_err(|e| rpc(internal(e)))?
            }
        });
    }
    Ok(())
}

impl nvim::SessionLookupPort for LiveRegistry {
    fn get(&self, id: &str) -> crate::tmux::Result<Value> {
        SessionLookupPort::get(self, id).map_err(|e| crate::tmux::Error::new(e.code, e.message))
    }
    fn on_session_update(&self, listener: nvim::Listener) -> nvim::Unsubscribe {
        let guard = self.bus.subscribe(move |e| {
            if let SessionUpdate::Session(id) = e {
                listener(id)
            }
        });
        Box::new(move || drop(guard))
    }
}
impl SessionLookupPort for SessionCore {
    fn get(&self, id: &str) -> Result<Value> {
        self.registry().get(id)
    }
}
impl SessionLifecyclePort for SessionCore {
    fn launch_outcome(&self, reservation: &LaunchReservation, generation: u64) -> LaunchOutcome {
        self.outcome(reservation, generation)
    }
    fn start(
        &self,
        request: Value,
        prompt: Option<String>,
        instruction: Option<String>,
        reservation: Option<LaunchReservation>,
        hooks: Option<Arc<dyn LaunchHooks>>,
    ) -> Task<'_, Value> {
        Box::pin(async move {
            let input = super::start_params::parse(&request, false)
                .map_err(|e| Error::new("INVALID_REQUEST", e.message))?;
            self.start_validated(input, prompt, instruction, reservation, hooks)
                .await
        })
    }
    fn resume<'a>(&'a self, id: &'a str) -> Task<'a, Value> {
        Box::pin(self.resume_session(id))
    }
    fn stop<'a>(&'a self, id: &'a str, force: bool) -> Task<'a> {
        Box::pin(self.stop_session(id, force, false))
    }
}
