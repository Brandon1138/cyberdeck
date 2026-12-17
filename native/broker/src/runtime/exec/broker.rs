use super::*;
use crate::runtime::gateway::{GatewayBinding, ReportChannel, WorkerGateway};
use network::WorkerEgressProxy;
use std::sync::atomic::Ordering;
use tokio::task::JoinHandle;

pub type Lookup = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;
pub type Submit = Arc<dyn Fn(Value) -> Task<'static, Value> + Send + Sync>;
pub struct RuntimeOptions {
    pub state_directory: PathBuf,
    pub config: Value,
    pub lookup: Lookup,
    pub submit: Option<Submit>,
    pub activity: Option<Arc<dyn ActivitySink>>,
    pub grant: Option<Arc<dyn TrustGrant>>,
    pub runner: Arc<dyn CommandRunner>,
    pub factory: Arc<dyn SessionRuntimeAdapter>,
}
impl RuntimeOptions {
    pub fn new(state_directory: PathBuf, config: Value, lookup: Lookup) -> Self {
        Self {
            state_directory,
            config,
            lookup,
            submit: None,
            activity: None,
            grant: None,
            runner: Arc::new(HostCommandRunner(tokio::runtime::Handle::current())),
            factory: Arc::new(crate::runtime::HostExecutor),
        }
    }
}
struct Reports {
    store: Arc<ExecutionStore>,
    lookup: Lookup,
    submit: Submit,
}
impl ReportChannel for Reports {
    fn active(&self, b: &GatewayBinding) -> bool {
        self.store.get(&b.worker_id).is_some_and(|r| {
            r["ref"]["executionId"] == b.execution_id && r["ref"]["generation"] == b.generation
        }) && (self.lookup)(&b.worker_id).is_some_and(|s| {
            s["executionState"] == "active"
                && s["generation"] == b.generation
                && s["execution"]["executionId"] == b.execution_id
        })
    }
    fn submit(&self, v: Value) -> Task<'_, Value> {
        (self.submit)(v)
    }
}
pub struct BrokerExecutionRuntime {
    pub executions: Arc<ExecutionCoordinator>,
    pub gateway_port: Option<u16>,
    pub(super) root: PathBuf,
    pub(super) container: Option<Arc<OrbStackExecutor>>,
    pub(super) lookup: Lookup,
    contexts: Option<Arc<dyn ContainerContexts>>,
    gateway: Option<Arc<WorkerGateway>>,
    proxy: tokio::sync::Mutex<Option<WorkerEgressProxy>>,
    work: tokio::sync::Mutex<Vec<JoinHandle<()>>>,
    closing: CancellationToken,
    runner: Arc<dyn CommandRunner>,
    isolation: bool,
}
impl BrokerExecutionRuntime {
    /// Open under the startup lock before admission.
    /// Share executions with SessionRuntimeAssembly, adapter() with the registry,
    /// and install_health with its writable MethodRegistry.
    pub async fn open(o: RuntimeOptions) -> Result<Arc<Self>> {
        let live = LiveHealth::default();
        let store =
            ExecutionStore::open(o.state_directory.clone(), live.clone(), o.activity).await?;
        let host = Arc::new(HostExecutor::new(o.factory.clone()));
        let mut gateway = None;
        let mut gateway_port = None;
        let mut proxy = None;
        let mut container = None;
        let mut contexts: Option<Arc<dyn ContainerContexts>> = None;
        let config = &o.config["containerRuntime"];
        if !config.is_null() {
            let submit = o.submit.ok_or_else(|| err("GATEWAY_REQUEST_FAILED"))?;
            let profile = ContainerProfile::from_config(config)?;
            let client = OrbStackClient::new(text(&config["endpoint"]).into(), o.runner.clone())?;
            let root = o.state_directory.join("containers");
            let gw = Arc::new(WorkerGateway::default());
            let port = gw
                .listen(Arc::new(Reports {
                    store: store.clone(),
                    lookup: o.lookup.clone(),
                    submit,
                }))
                .await?;
            let egress = WorkerEgressProxy::listen().await?;
            let ctx = Arc::new(BrokerContainerContexts {
                root: root.clone(),
                config: config.clone(),
                runner: o.runner.clone(),
                gateway: gw.clone(),
                port,
                grant: o.grant,
            });
            container = Some(Arc::new(OrbStackExecutor::new(
                client,
                profile,
                ctx.clone(),
                o.factory,
                root.join("evidence"),
                egress.port,
                live,
            )?));
            contexts = Some(ctx);
            gateway_port = Some(port);
            gateway = Some(gw);
            proxy = Some(egress);
        }
        let backend = container
            .as_ref()
            .map(|b| b.clone() as Arc<dyn WorkerExecutionPort>);
        let executions = Arc::new(ExecutionCoordinator::new(
            store,
            host,
            backend,
            contexts.clone(),
            o.config["workerExecution"].clone(),
            config["attemptTimeoutMinutes"].as_i64().unwrap_or(60) * 60000,
        ));
        let closing = CancellationToken::new();
        let mut work = vec![];
        if container.is_some() {
            let (exec, lookup, stop) = (executions.clone(), o.lookup.clone(), closing.clone());
            let mut recovered = recover(&exec).await;
            work.push(tokio::spawn(async move {
                while !recovered {
                    tokio::select! {
                        _=stop.cancelled()=>return,
                        _=tokio::time::sleep(Duration::from_secs(15))=>recovered=recover(&exec).await
                    }
                }
                tokio::join!(timeouts(&exec, &stop), cleanup(&exec, &stop, &lookup));
            }));
        }
        Ok(Arc::new(Self {
            executions,
            root: o.state_directory,
            container,
            contexts,
            gateway,
            gateway_port,
            proxy: proxy.into(),
            work: work.into(),
            closing,
            runner: o.runner,
            lookup: o.lookup,
            isolation: config["codexWorkspaceIsolation"] == "container",
        }))
    }
    pub fn broker_id(&self) -> &str {
        &self.executions.store.broker_id
    }
    pub fn adapter(
        &self,
        host: Arc<dyn ProviderSessionAdapter>,
    ) -> Arc<dyn ProviderSessionAdapter> {
        if self.container.is_none() {
            return host;
        }
        Arc::new(ContainerProviderAdapter {
            host,
            root: self.root.join("containers"),
            runner: self.runner.clone(),
            container_isolation: self.isolation,
        })
    }
    pub fn live_health(&self) -> LiveHealth {
        self.executions.store.health.clone()
    }
    pub async fn modal_cwd(&self, id: &str, cwd: &str) -> Option<String> {
        let s = (self.lookup)(id)?;
        if s["cwd"] != cwd {
            return None;
        }
        if s["executor"] != CONTAINER {
            return Some(cwd.into());
        }
        let row = self.executions.store.get(id)?;
        let r = &row["ref"];
        if r["executionId"] != s["execution"]["executionId"] || r["generation"] != s["generation"] {
            return None;
        }
        let ctx = self.contexts.as_ref()?.get(r).await.ok()??;
        if ctx["workspace"]["hostPath"] != cwd {
            return None;
        }
        ctx["workspace"]["source"].as_str().map(str::to_owned)
    }
    pub async fn close(&self) {
        self.closing.cancel();
        self.executions.close_admission().await;
        self.executions.drain_exits().await;
        for task in self.work.lock().await.drain(..) {
            let _ = task.await;
        }
        if let Some(g) = &self.gateway {
            g.close().await
        }
        if let Some(p) = self.proxy.lock().await.take() {
            p.close().await
        }
    }
}
impl Drop for BrokerExecutionRuntime {
    fn drop(&mut self) {
        self.closing.cancel()
    }
}
async fn recover(exec: &ExecutionCoordinator) -> bool {
    let ok = match exec.reconcile().await {
        Ok(report) => report["unreachable"] == json!([]),
        Err(_) => {
            exec.store.health.failure();
            false
        }
    };
    exec.reachable.store(ok, Ordering::Release);
    exec.store.health.changed();
    ok
}
async fn timeouts(exec: &ExecutionCoordinator, stop: &CancellationToken) {
    let store = &exec.store;
    loop {
        let deadline = store.next_deadline(Sweep::Timeout);
        let delay = deadline
            .map(|t| (t - now()).clamp(0, 60000) as u64)
            .unwrap_or_default();
        tokio::select! {biased;
            _=stop.cancelled()=>return,
            _=store.changes[0].notified()=>continue,
            _=tokio::time::sleep(Duration::from_millis(delay)),if deadline.is_some()=>{}
        }
        if deadline.is_some_and(|t| t <= now()) && exec.expire_attempts(None).await.is_err() {
            store.health.failure()
        }
    }
}
async fn cleanup(exec: &ExecutionCoordinator, stop: &CancellationToken, lookup: &Lookup) {
    let store = &exec.store;
    let mut timer = None;
    loop {
        if store.next_deadline(Sweep::Cleanup).is_none() {
            timer = None
        } else if timer.is_none() {
            timer = Some(tokio::time::Instant::now() + Duration::from_secs(60))
        }
        tokio::select! {biased;
            _=stop.cancelled()=>return,
            _=store.changes[1].notified()=>continue,
            _=tokio::time::sleep_until(timer.unwrap_or_else(tokio::time::Instant::now)),if timer.is_some()=>{}
        }
        timer = None;
        for row in store.due(Sweep::Cleanup, None) {
            if stop.is_cancelled() {
                return;
            }
            let id = text(&row["ref"]["sessionId"]);
            if store.still_due(Sweep::Cleanup, &row, None)
                && lookup(id).is_none()
                && exec.retire(id).await.is_err()
            {
                store.health.failure()
            }
        }
    }
}
