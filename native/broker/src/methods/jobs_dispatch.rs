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
use parking_lot::Condvar;
use std::{
    collections::{HashSet, VecDeque},
    sync::Weak,
    time::{Duration, Instant},
};
use tokio::runtime::Handle;
type Plane = Mutex<Option<(JobControlPlane, Value)>>;
type Listener = Arc<dyn Fn(&Value) + Send + Sync>;
type Unsubscribe = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Pending {
    reserved: HashSet<String>,
    queue: VecDeque<Value>,
    running: bool,
    closed: bool,
}
pub(super) struct Reports {
    live: Weak<Plane>,
    state: Mutex<Pending>,
    drained: Condvar,
    subscriptions: Mutex<Vec<Unsubscribe>>,
}
impl Reports {
    pub(super) fn new(live: &Arc<Plane>) -> Arc<Self> {
        Arc::new(Self {
            live: Arc::downgrade(live),
            state: Mutex::default(),
            drained: Condvar::new(),
            subscriptions: Mutex::default(),
        })
    }
    fn listen(self: &Arc<Self>) -> Listener {
        let weak = Arc::downgrade(self);
        let runtime = Handle::current();
        Arc::new(move |report| {
            if let Some(reports) = weak.upgrade() {
                // A provider may finish on a native observer thread.
                let _guard = runtime.enter();
                reports.publish(report)
            }
        })
    }
    fn publish(self: Arc<Self>, report: &Value) {
        let Some(id) = report["jobId"].as_str() else {
            return;
        };
        let spawn = {
            let mut s = self.state.lock();
            if s.closed || !s.reserved.remove(id) {
                return;
            }
            s.queue.push_back(report.clone());
            !std::mem::replace(&mut s.running, true)
        };
        if spawn {
            crate::server::writers::spawn(move || self.pump());
        }
    }
    fn pump(&self) {
        loop {
            let report = {
                let mut s = self.state.lock();
                let Some(report) = s.queue.pop_front() else {
                    s.running = false;
                    self.drained.notify_all();
                    return;
                };
                report
            };
            if let Some(live) = self.live.upgrade()
                && let Some((plane, _)) = live.lock().as_mut()
                && let Err(e) = plane.report(&report)
            {
                tracing::error!(code=%e.code(),"job report persistence failed")
            }
        }
    }
    pub(super) fn shutdown(&self) {
        // No plane lock here. Reports racing cancellation still have to settle.
        let mut s = self.state.lock();
        let deadline = Instant::now() + Duration::from_secs(5);
        while s.running || !s.reserved.is_empty() {
            if self.drained.wait_until(&mut s, deadline).timed_out() {
                tracing::warn!(
                    pending = s.reserved.len(),
                    "provider cancellation drain deadline"
                );
                break;
            }
        }
        s.closed = true;
        drop(s);
        for unsubscribe in self.subscriptions.lock().drain(..) {
            unsubscribe()
        }
    }
}
impl Drop for Reports {
    fn drop(&mut self) {
        for unsubscribe in self.subscriptions.get_mut().drain(..) {
            unsubscribe()
        }
    }
}

struct Guarded {
    provider: Box<dyn Adapter>,
    policy: Arc<Value>,
    reports: Arc<Reports>,
}
impl Adapter for Guarded {
    fn dispatch(&self, request: &Value) -> Result<(), String> {
        let r = &request["request"];
        let executor = r["executor"]
            .as_str()
            .or(self.policy["defaultExecutor"].as_str())
            .unwrap_or("host");
        let profile = if executor == "host" {
            self.policy["hostProfile"]
                .as_str()
                .unwrap_or("host-compatible")
        } else {
            self.policy["containerProfile"]
                .as_str()
                .unwrap_or("ordinary")
        };
        if r.get("executionProfile").is_some_and(|p| p != profile) {
            return Err("EXECUTION_PROFILE_REFUSED".into());
        }
        if executor != "host" {
            return Err("JOB_EXECUTOR_UNSUPPORTED".into());
        }
        let id = request["jobId"].as_str().expect("job id");
        {
            // Reserve before spawning so a fast exit can never outrun its slot.
            let mut s = self.reports.state.lock();
            if s.closed || s.reserved.len() + s.queue.len() >= 1024 {
                return Err("Job report queue at capacity".into());
            }
            if !s.reserved.insert(id.into()) {
                return Err(format!("Job {id} was already dispatched"));
            }
        }
        let result = self.provider.dispatch(request);
        if result.is_err() {
            self.reports.state.lock().reserved.remove(id);
        }
        result
    }
    fn cancel(&self, p: &Value) -> store::Result<Value> {
        self.provider.cancel(p)
    }
}
struct Headless<P: DispatchProvider>(JobDispatchAdapter<P>, Handle);
impl<P: DispatchProvider> Adapter for Headless<P> {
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
        let policy = Arc::new(config["workerExecution"].clone());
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
                Box::new(Guarded {
                    provider,
                    policy: policy.clone(),
                    reports: reports.clone(),
                }),
            )
        };
        register("codex", Box::new(codex));
        register("claude", Box::new(claude));
        register(
            cursor.provider(),
            Box::new(Headless(cursor, handle.clone())),
        );
        register(agy.provider(), Box::new(Headless(agy, handle)));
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
        crate::server::writers::spawn(move || {
            let service = ControlMethods::for_state(
                Arc::new(ReadContext { state_dir: root }),
                Sources::default(),
            );
            service.start().unwrap();
            let fake = Guarded {
                policy: Arc::new(json!({})),
                provider: Box::new(Immediate(service.reports.listen())),
                reports: service.reports.clone(),
            };
            service
                .jobs
                .lock()
                .as_mut()
                .unwrap()
                .0
                .register_adapter("codex", Box::new(fake));
            let f = jsjson::parse(include_str!("../../tests/oracles/rt-jobs/jobs.json")).unwrap();
            let accepted = service
                .call("job.submit", &f["calls"][0]["params"])
                .unwrap();
            assert_eq!(accepted["job"]["lifecycle"]["status"], "dispatched");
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
