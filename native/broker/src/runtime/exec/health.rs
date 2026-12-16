use super::*;
use crate::{
    projection::{
        context::ReadContext,
        shared::{Cache, Shared},
    },
    protocol::{MethodResult, RpcError},
    server::{Connection, Method, MethodRegistry},
};
use futures::future::BoxFuture;
use serde_json::value::RawValue;
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
};
#[derive(Default)]
struct Counters {
    generation: AtomicU64,
    failures: AtomicU64,
    telemetry: Mutex<Option<Arc<Value>>>,
    shared: OnceLock<Arc<Shared>>,
}
#[derive(Clone, Default)]
pub struct LiveHealth(Arc<Counters>);
impl LiveHealth {
    pub fn changed(&self) {
        self.0.generation.fetch_add(1, Ordering::Release);
    }
    pub fn generation(&self) -> u64 {
        self.0.generation.load(Ordering::Acquire)
    }
    pub fn failure(&self) {
        self.0.failures.fetch_add(1, Ordering::Relaxed);
        self.changed()
    }
    pub(super) fn committed(&self) {
        self.changed();
        if let Some(s) = self.0.shared.get() {
            s.invalidate(Cache::Catalog)
        }
    }
    /// Publish the complete queue/drop/budget snapshot after a sink change.
    pub fn publish_telemetry(&self, value: Value) {
        *self.0.telemetry.lock() = Some(Arc::new(value));
        self.changed();
    }
}
impl BrokerExecutionRuntime {
    pub fn health(&self) -> Value {
        let live = &self.executions.store.health;
        let mut reply = json!({"configured":self.container.is_some(),"reachable":self.executions.reachable.load(Ordering::Acquire),"failures":live.0.failures.load(Ordering::Acquire)});
        if let Some(container) = &self.container {
            reply["slots"] = container.slots.snapshot();
            reply["profile"] = container.profile.support();
        }
        let rows = self.executions.store.list();
        reply["retainedFailures"] = Value::Array(
            rows.iter()
                .filter(|r| r["phase"] == "failed" && r["ref"]["executor"] == CONTAINER)
                .map(|r| {
                    let id = &r["ref"]["sessionId"];
                    let mut item = json!({"sessionId":id});
                    if let Some(v) = r.get("failure") {
                        item["failure"] = v.clone()
                    }
                    item["cleanupFailed"] = (r["cleanupFailed"] == true).into();
                    if let Some(v) = r.get("cleanupEligibleAt") {
                        item["cleanupEligibleAt"] = v.clone()
                    }
                    item["registered"] = (self.lookup)(text(id)).is_some().into();
                    item
                })
                .collect(),
        );
        reply["records"] = Value::Array(rows.iter().map(|r| (**r).clone()).collect());
        reply
    }
    /// RT-SEAM(rt-session-core): call once after registration of writable
    /// session reads. Shadow and the no-runtime startup path retain their handlers.
    pub fn install_health(self: &Arc<Self>, registry: &mut MethodRegistry) {
        let shared = registry.reads(Arc::new(ReadContext {
            state_dir: self.root.clone(),
        }));
        let _ = self.executions.store.health.0.shared.set(shared.clone());
        for name in ["execution.health", "telemetry.health"] {
            registry.wrap_read(name, |prior| {
                Box::new(LiveRead {
                    runtime: self.clone(),
                    shared: shared.clone(),
                    telemetry: name == "telemetry.health",
                    prior,
                    last: Default::default(),
                })
            })
        }
    }
}
struct Entry {
    generation: [u64; 3],
    params: Box<RawValue>,
    value: Value,
}
struct LiveRead {
    runtime: Arc<BrokerExecutionRuntime>,
    shared: Arc<Shared>,
    telemetry: bool,
    prior: Arc<dyn Method>,
    last: Mutex<Option<Entry>>,
}
impl LiveRead {
    fn generation(&self) -> [u64; 3] {
        [
            self.shared.generation(Cache::Config),
            self.shared.generation(Cache::Catalog),
            self.runtime.executions.store.health.generation(),
        ]
    }
}
fn small(v: &Value) -> bool {
    // Bound the walk before visiting children, even for large catalogs.
    fn visit(v: &Value, nodes: &mut usize, bytes: &mut usize) -> bool {
        if *nodes == 0 {
            return false;
        }
        *nodes -= 1;
        let size = match v {
            Value::String(s) => s.len(),
            Value::Object(o) if o.len() <= *nodes => o.keys().map(String::len).sum(),
            Value::Object(_) => return false,
            Value::Array(a) if a.len() > *nodes => return false,
            _ => 0,
        };
        if size > *bytes {
            return false;
        }
        *bytes -= size;
        match v {
            Value::Array(a) => a.iter().all(|n| visit(n, nodes, bytes)),
            Value::Object(o) => o.values().all(|n| visit(n, nodes, bytes)),
            _ => true,
        }
    }
    visit(v, &mut 64, &mut 8192)
}
impl Method for LiveRead {
    fn call(&self, conn: Connection, params: Box<RawValue>) -> BoxFuture<'_, MethodResult> {
        let generation = self.generation();
        let cacheable = params.get().len() <= 512;
        if cacheable
            && let Some(last) = self.last.try_lock()
            && let Some(entry) = last.as_ref()
            && generation == entry.generation
            && params.get() == entry.params.get()
        {
            return Box::pin(std::future::ready(Ok(entry.value.clone())));
        }
        Box::pin(async move {
            let value = if self.telemetry {
                let snapshot = self
                    .runtime
                    .executions
                    .store
                    .health
                    .0
                    .telemetry
                    .lock()
                    .clone();
                match snapshot {
                    Some(v) => (*v).clone(),
                    None => self.prior.call(conn, params.clone()).await?,
                }
            } else {
                let runtime = self.runtime.clone();
                tokio::task::spawn_blocking(move || runtime.health())
                    .await
                    .map_err(|e| RpcError::new("RUNTIME_ERROR", e.to_string()))?
            };
            if cacheable
                && small(&value)
                && let Some(mut last) = self.last.try_lock()
                && generation == self.generation()
            {
                *last = Some(Entry {
                    generation,
                    params,
                    value: value.clone(),
                });
            }
            Ok(value)
        })
    }
}
