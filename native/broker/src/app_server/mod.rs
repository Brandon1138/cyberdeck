//! One supervised stdio child per explicitly selected Codex job.
mod defaults;
mod job;
mod process;
mod protocol;
mod run;
pub use defaults::*;
pub use process::*;
pub use protocol::*;

use crate::{
    jsjson,
    store::{
        self,
        artifacts::ArtifactStore,
        control_leases::WorktreeLeaseManager,
        jobs::{self, Sources},
    },
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, watch},
};

pub const APP_SERVER_PROTOCOL_FAMILY: &str = "v2";
pub const APP_SERVER_COMPATIBLE_CODEX_MINOR: &str = "0.144";
pub const PROVIDER: &str = "codex";
pub trait LeasePort: Send + Sync {
    fn acquire(&self, params: &Value) -> store::Result<Value>;
    fn renew(&self, grant: &Value, ttl_ms: u64) -> store::Result<Value>;
    fn release(&self, grant: &Value) -> store::Result<()>;
}
impl LeasePort for Mutex<WorktreeLeaseManager> {
    fn acquire(&self, p: &Value) -> store::Result<Value> {
        self.lock().acquire(p)
    }
    fn renew(&self, g: &Value, ttl: u64) -> store::Result<Value> {
        self.lock().renew(g, Some(ttl))
    }
    fn release(&self, g: &Value) -> store::Result<()> {
        self.lock().release(g).map(drop)
    }
}
pub trait ArtifactWritePort: Send + Sync {
    fn write(&self, content: &str, metadata: &Value) -> store::Result<Value>;
}
impl ArtifactWritePort for ArtifactStore {
    fn write(&self, content: &str, metadata: &Value) -> store::Result<Value> {
        self.put(jsjson::node_utf8(content).as_bytes(), metadata)
            .map(|mut row| row["descriptor"].take())
    }
}
pub struct Options {
    pub spawn: Arc<dyn AppServerSpawn>,
    pub sources: Sources,
    pub timeout_ms: Option<u64>,
    pub request_timeout_ms: u64,
    pub max_frame_bytes: usize,
    pub max_output_bytes: usize,
    pub compatible_codex_minor: String,
    pub lease_manager: Option<Arc<dyn LeasePort>>,
    pub lease_ttl_ms: Option<u64>,
    pub artifact_store: Option<Arc<dyn ArtifactWritePort>>,
    pub source_environment: Option<Environment>,
    pub policy: Arc<dyn LaunchPolicy>,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            spawn: Arc::new(StdioSpawn),
            sources: Sources::default(),
            timeout_ms: None,
            request_timeout_ms: 5000,
            max_frame_bytes: DEFAULT_FRAME_BYTES,
            max_output_bytes: 1024 * 1024,
            compatible_codex_minor: APP_SERVER_COMPATIBLE_CODEX_MINOR.into(),
            lease_manager: None,
            lease_ttl_ms: None,
            artifact_store: None,
            source_environment: None,
            policy: Arc::new(Defaults),
        }
    }
}
type Callback = Arc<dyn Fn(&Value) + Send + Sync>;
#[derive(Default)]
struct Listeners(Mutex<indexmap::IndexMap<u64, Callback>>);
impl Listeners {
    fn add(self: &Arc<Self>, listener: Callback) -> Box<dyn FnOnce() + Send> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.0.lock().insert(id, listener);
        let weak = Arc::downgrade(self);
        Box::new(move || {
            if let Some(list) = weak.upgrade() {
                list.0.lock().shift_remove(&id);
            }
        })
    }
    fn emit(&self, v: &Value) {
        let listeners: Vec<_> = self.0.lock().values().cloned().collect();
        for callback in listeners {
            callback(v)
        }
    }
}
#[derive(Default)]
struct Registry {
    running: HashMap<String, watch::Sender<Option<Option<String>>>>,
    seen: HashSet<String>,
}
struct Inner {
    options: Options,
    registry: Mutex<Registry>,
    reports: Arc<Listeners>,
    progress: Arc<Listeners>,
}
#[derive(Clone)]
pub struct AppServerJobDispatchAdapter {
    inner: Arc<Inner>,
    runtime: Handle,
}

static DISPATCH: LazyLock<Value> = LazyLock::new(|| {
    let records = jsjson::parse(include_str!("../projection/agents/records.json"))
        .expect("job record schemas");
    let props = &records["job"]["properties"]["state"]["properties"]["record"]["properties"];
    json!({"type":"object","properties":{"schemaVersion":props["schemaVersion"],"jobId":props["id"],
        "correlationId":props["correlationId"],"request":props["request"]},"required":["jobId","correlationId","request"]})
});
impl AppServerJobDispatchAdapter {
    pub fn new(options: Options, runtime: Handle) -> Result<Self> {
        for (name, value) in [
            ("timeoutMs", options.timeout_ms),
            ("requestTimeoutMs", Some(options.request_timeout_ms)),
            ("maxFrameBytes", Some(options.max_frame_bytes as u64)),
            ("maxOutputBytes", Some(options.max_output_bytes as u64)),
            ("leaseTtlMs", options.lease_ttl_ms),
        ] {
            if let Some(value) = value {
                protocol::positive(name, value)?
            }
        }
        Ok(Self {
            runtime,
            inner: Arc::new(Inner {
                options,
                registry: Mutex::default(),
                reports: Arc::default(),
                progress: Arc::default(),
            }),
        })
    }
    pub fn active_job_count(&self) -> usize {
        self.inner.registry.lock().running.len()
    }
    pub fn on_report(
        &self,
        f: impl Fn(&Value) + Send + Sync + 'static,
    ) -> Box<dyn FnOnce() + Send> {
        self.inner.reports.add(Arc::new(f))
    }
    pub fn on_progress(
        &self,
        f: impl Fn(&Value) + Send + Sync + 'static,
    ) -> Box<dyn FnOnce() + Send> {
        self.inner.progress.add(Arc::new(f))
    }
    pub async fn dispatch(&self, input: &Value) -> Result<Value> {
        let request = jobs::schema::parse_as(&DISPATCH, input, false)
            .map_err(|e| Error::plain(e.to_string()))?;
        if request["request"]["provider"] != "codex" {
            return Err(Error::plain(
                "App Server transport accepts only explicit provider codex",
            ));
        }
        let id = request["jobId"].as_str().expect("validated job id");
        let (cancel, receiver) = watch::channel(None);
        {
            let mut registry = self.inner.registry.lock();
            if !registry.seen.insert(id.into()) {
                return Err(Error::plain(format!("Job {id} was already dispatched")));
            }
            // Even lease acquisition and process creation can race a cancel.
            registry.running.insert(id.into(), cancel);
        }
        let (tx, rx) = oneshot::channel();
        let supervisor = self.inner.clone().run(request, tx, receiver);
        self.runtime
            .spawn(crate::server::writers::track(supervisor));
        rx.await
            .map_err(|_| Error::plain("App Server transport closed"))?
    }
    pub fn cancel(&self, request: &Value) -> Value {
        let id = request["jobId"].as_str().unwrap_or_default();
        let registry = self.inner.registry.lock();
        if let Some(cancel) = registry.running.get(id) {
            let reason = request["reason"].as_str().map(str::to_owned);
            cancel.send_modify(|current| {
                if current.is_none() || reason.is_some() {
                    *current = Some(reason)
                }
            });
            json!({"accepted":true,"jobId":id})
        } else {
            let code = if registry.seen.contains(id) {
                "JOB_ALREADY_TERMINAL"
            } else {
                "JOB_NOT_FOUND"
            };
            json!({"accepted":false,"jobId":id,"code":code})
        }
    }
}

impl jobs::Adapter for AppServerJobDispatchAdapter {
    fn begin(&self, request: &Value) -> jobs::Handshake {
        let adapter = self.clone();
        let input = request.clone();
        Box::pin(async move {
            adapter
                .dispatch(&input)
                .await
                .map(drop)
                .map_err(|e| e.to_string())
        })
    }
    // Compatibility for the standalone synchronous store API only.
    fn dispatch(&self, request: &Value) -> std::result::Result<(), String> {
        self.runtime
            .block_on(self.dispatch(request))
            .map(drop)
            .map_err(|e| e.to_string())
    }
    fn cancel(&self, request: &Value) -> store::Result<Value> {
        Ok(self.cancel(request))
    }
}

#[cfg(test)]
mod tests;
