//! Writable composition. The gateway reuses the installed worker.event.submit
//! method, including its queue, validation, credential custody and idempotency.
use super::*;
use crate::{
    BrokerError,
    runtime::{
        contract::{RegistryError, SessionLookupPort, Task},
        exec::{ActivitySink, BrokerExecutionRuntime, RuntimeOptions, TrustGrant},
    },
    server::{Connection, Method, writers},
};
use std::sync::Weak;

struct Activity(Weak<Shared>);
impl ActivitySink for Activity {
    fn append(&self, event: Value) -> Task<'_> {
        let shared = self.0.upgrade();
        Box::pin(async move {
            writers::spawn(move || {
                if let Some(shared) = shared
                    && let Some(recorder) = shared.coordination.activity.lock().as_mut()
                {
                    recorder
                        .capture_projection(event)
                        .map_err(|e| RegistryError::new(e.code(), e.to_string()))?;
                }
                Ok(())
            })
            .await
            .map_err(std::io::Error::other)?
        })
    }
}

struct Grants(std::path::PathBuf);
impl TrustGrant for Grants {
    fn allows<'a>(&'a self, cwd: &'a str) -> Task<'a, bool> {
        let (root, cwd) = (self.0.clone(), cwd.to_owned());
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                crate::methods::sessions::core::wire::granted(&root, &cwd)
            })
            .await
            .map_err(|e| RegistryError::new("INTERNAL_ERROR", e.to_string()))
        })
    }
}

fn submit_via(handler: Weak<dyn Method>, input: Value) -> Task<'static, Value> {
    Box::pin(async move {
        let failed = || RegistryError::new("GATEWAY_REQUEST_FAILED", "GATEWAY_REQUEST_FAILED");
        let method = handler.upgrade().ok_or_else(failed)?;
        let params = RawValue::from_string(jsjson::stringify(&input).map_err(|_| failed())?)
            .map_err(|_| failed())?;
        let (connection, _rx) = Connection::new();
        method.call(connection, params).await.map_err(|_| failed())
    })
}

impl MethodRegistry {
    pub(crate) fn execution(&self) -> Option<Arc<BrokerExecutionRuntime>> {
        self.feed
            .as_ref()?
            .control
            .get()?
            .upgrade()?
            .execution
            .get()
            .cloned()
    }
}

impl ControlMethods {
    pub(crate) fn install_execution(
        &self,
        registry: &mut MethodRegistry,
        config: Value,
    ) -> Result<(), BrokerError> {
        let core = registry.sessions().expect("writable session owner");
        let live = Arc::downgrade(core.registry());
        let root = self.shared.ctx.state_dir.clone();
        let mut submit = None;
        if !config["containerRuntime"].is_null() {
            registry.wrap_read("worker.event.submit", |method| {
                submit = Some(Arc::downgrade(&method));
                Box::new(move |connection, params| {
                    let method = method.clone();
                    async move { method.call(connection, params).await }
                })
            });
        }
        let open = async {
            let mut opts = RuntimeOptions::new(
                root.clone(),
                config,
                Arc::new(move |id| live.upgrade()?.get(id).ok()),
            );
            if let Some(method) = submit {
                opts.submit = Some(Arc::new(move |v| submit_via(method.clone(), v)));
            }
            opts.activity = Some(Arc::new(Activity(Arc::downgrade(&self.shared))));
            opts.grant = Some(Arc::new(Grants(root)));
            BrokerExecutionRuntime::open(opts).await
        };
        // Production enters here on the startup blocking worker. Standalone
        // synchronous recovery also supports the host-only offline harness.
        let runtime = if tokio::runtime::Handle::try_current().is_ok() {
            futures::executor::block_on(open)
        } else {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(open)
        }
        .map_err(std::io::Error::other)?;
        // rt-agents: bind attempt renewal (agent.lease.control renew) to this coordinator.
        if let Some(feed) = registry.feed.clone() {
            crate::methods::leases::workers::bind_execution(&feed, &runtime);
        }
        for provider in ["claude", "codex", "cursor", "antigravity", "grok"] {
            let host = core
                .registry()
                .adapter(provider)
                .map_err(std::io::Error::other)?;
            core.registry().register_adapter(runtime.adapter(host));
        }
        if !core.install_executor(runtime.executions.clone()) {
            return Err(std::io::Error::other("Session executor already installed").into());
        }
        runtime.install_health(registry);
        self.execution
            .set(runtime)
            .map_err(|_| std::io::Error::other("Execution runtime already installed"))?;
        Ok(())
    }
}
