//! One report subscription per provider. Provider callbacks only publish to a
//! reserved slot. A single tracked blocking writer serializes settlement and pump.
use super::*;
use crate::{
    app_server,
    providers::{
        self,
        antigravity::dispatch_adapter::AntigravityJobDispatchAdapter,
        claude::{self, dispatch::ClaudeJobDispatchAdapter},
        cursor::dispatch_adapter::{
            CursorJobDispatchAdapter, DispatchProvider, JobDispatchAdapter,
        },
    },
    store::{self, artifacts::ArtifactStore, jobs::Adapter},
};
use tokio::runtime::Handle;
type Listener = Arc<dyn Fn(&Value) + Send + Sync>;
#[path = "control/driver.rs"]
mod driver;
pub(super) use driver::{Pump, Reports};

struct Headless<P: DispatchProvider>(Arc<JobDispatchAdapter<P>>, Handle);
impl<P: DispatchProvider> Adapter for Headless<P> {
    fn begin(&self, request: &Value) -> store::jobs::Handshake {
        let adapter = self.0.clone();
        let request = request.clone();
        Box::pin(async move {
            adapter
                .dispatch(&request)
                .await
                .map(drop)
                .map_err(|e| e.to_string())
        })
    }
    fn dispatch(&self, r: &Value) -> Result<(), String> {
        self.1
            .block_on(self.0.dispatch(r))
            .map(drop)
            .map_err(|e| e.to_string())
    }
    fn cancel(&self, r: &Value) -> store::Result<Value> {
        Ok(self
            .0
            .cancel(r["jobId"].as_str().expect("job id"), r["reason"].as_str()))
    }
}
struct Policy;
impl app_server::LaunchPolicy for Policy {
    fn environment(
        &self,
        source: &app_server::Environment,
        request: &Value,
    ) -> app_server::Environment {
        providers::environment::job_launch_environment(
            source,
            "codex",
            request["cwd"].as_str().unwrap_or_default(),
            request,
            Default::default(),
        )
    }
    fn instruction(&self, text: &str, mode: Option<&str>) -> String {
        providers::worker::apply_worker_mode(
            text,
            mode,
            &providers::source_environment(),
            &std::env::home_dir().unwrap_or_default(),
        )
    }
}
fn internal(e: impl ToString) -> RpcError {
    RpcError::new("INTERNAL_ERROR", e.to_string())
}
impl ControlMethods {
    pub(super) fn install(
        &self,
        plane: &mut JobControlPlane,
        handle: Handle,
    ) -> Result<(), RpcError> {
        let reports = &self.reports;
        let config = self.shared.config().map_err(rpc)?;
        let policy = &config["workerExecution"];
        let options = app_server::Options {
            sources: self.sources.clone(),
            lease_manager: Some(self.leases.clone()),
            artifact_store: Some(Arc::new(ArtifactStore::new(&self.shared.ctx.state_dir))),
            policy: Arc::new(Policy),
            ..Default::default()
        };
        let codex = app_server::AppServerJobDispatchAdapter::new(options, handle.clone())
            .map_err(internal)?;
        let source = providers::source_environment();
        let mut claude = ClaudeJobDispatchAdapter::new(
            handle.clone(),
            claude::HeadlessOptions {
                source: source.clone(),
                policy_source: source,
                home: std::env::home_dir().unwrap_or_default(),
                include_partial_messages: false,
            },
        );
        claude.sources = self.sources.clone();
        #[cfg(test)]
        if let Some(spawn) = self.job_spawn.get() {
            claude.spawn = spawn.clone();
        }
        let cursor = CursorJobDispatchAdapter::new(Default::default()).map_err(internal)?;
        let agy = AntigravityJobDispatchAdapter::new(Default::default()).map_err(internal)?;
        let listener = reports.listen();
        let mut subscriptions = reports.subscriptions.lock();
        subscriptions.push(codex.on_report(move |row| listener(row)));
        subscriptions.push(
            codex.on_progress(|p| tracing::trace!(job_id=?p["jobId"],"app-server job progress")),
        );
        let id = claude.on_report(reports.listen());
        let copy = claude.clone();
        subscriptions.push(Box::new(move || copy.unsubscribe(id)));
        subscriptions.push(Box::new(cursor.on_report(reports.listen())));
        subscriptions.push(Box::new(agy.on_report(reports.listen())));
        let mut register = |id: &str, provider: Box<dyn Adapter>| {
            plane.register_adapter(
                id,
                Box::new(crate::runtime::exec::JobExecutionPolicy {
                    adapter: provider,
                    policy: policy.clone(),
                }),
            )
        };
        register("codex", Box::new(codex));
        register("claude", Box::new(claude));
        register(
            cursor.provider(),
            Box::new(Headless(Arc::new(cursor), handle.clone())),
        );
        register(agy.provider(), Box::new(Headless(Arc::new(agy), handle)));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    struct Immediate(Listener);
    impl Adapter for Immediate {
        fn dispatch(&self, r: &Value) -> Result<(), String> {
            let report = json!({"jobId":r["jobId"],"correlationId":r["correlationId"],"reportedAt":"2026-12-15T00:00:00.123Z",
            "result":{"outcome":"completed","summary":"ok","artifacts":[]}});
            std::thread::scope(|scope| {
                scope.spawn(|| (self.0)(&report)).join().unwrap();
            });
            (self.0)(&report);
            Ok(())
        }
        fn cancel(&self, _: &Value) -> store::Result<Value> {
            panic!()
        }
    }
    #[tokio::test]
    async fn synchronous_report_during_dispatch_settles_after_dispatched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_owned();
        let service = Arc::new(ControlMethods::for_state(
            Arc::new(ReadContext { state_dir: root }),
            Sources::default(),
        ));
        let copy = service.clone();
        crate::server::writers::spawn(move || {
            copy.start().unwrap();
            let fake = Immediate(copy.reports.listen());
            copy.jobs
                .lock()
                .as_mut()
                .unwrap()
                .0
                .register_adapter("codex", Box::new(fake));
        })
        .await
        .unwrap();
        let f = jsjson::parse(include_str!("../../tests/oracles/rt-jobs/jobs.json")).unwrap();
        let params =
            RawValue::from_string(jsjson::stringify(&f["calls"][0]["params"]).unwrap()).unwrap();
        let accepted = service.clone().job_rpc("job.submit", params).await.unwrap();
        assert_eq!(accepted["job"]["lifecycle"]["status"], "dispatched");
        crate::server::writers::spawn(move || {
            service.reports.shutdown();
            let live = service.jobs.lock();
            let entry = live.as_ref().unwrap().0.entries().next().unwrap();
            assert_eq!(entry["record"]["lifecycle"]["status"], "settled");
            assert_eq!(
                entry["record"]["lifecycle"]["result"]["outcome"],
                "completed"
            );
        })
        .await
        .unwrap()
    }
}

#[cfg(test)]
#[path = "control/races.rs"]
mod races;
