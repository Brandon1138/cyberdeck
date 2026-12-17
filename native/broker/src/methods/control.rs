//! Workflow and job mutations. All disk work runs on a blocking worker.
use crate::{
    jsjson,
    methods::RequestParams,
    projection::{agents::Agents, context::ReadContext, shared::Shared},
    protocol::{MethodResult, RpcError},
    server::MethodRegistry,
    store::{
        StoreError,
        control_leases::WorktreeLeaseManager,
        jobs::{JobControlPlane, Sources},
        workflows::WorkflowStore,
    },
};
use parking_lot::Mutex;
use serde_json::{Value, value::RawValue};
use std::sync::Arc;

#[cfg(test)]
mod composition;
#[path = "jobs_dispatch.rs"]
mod dispatch;
mod execution;
mod reads;
#[cfg(test)]
#[path = "jobs_tests.rs"]
pub(crate) mod wave_tests;
#[path = "workflow.rs"]
mod workflow;

// Keep wire ordering through the durable mutation and slot reservation.
// A provider handshake may outlive that turn, even on the same connection.
tokio::task_local! {
    pub(crate) static JOB_ORDER: std::cell::Cell<Option<tokio::sync::oneshot::Sender<()>>>;
}

mod params {
    use super::*;
    pub(super) fn parse(method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
        let input = raw.decode()?;
        crate::store::jobs::schema::params(method, &input)
            .map_err(|issues| crate::methods::invalid(&issues))
    }
}
const METHODS: [&str; 10] = [
    "job.submit",
    "job.delegate",
    "job.cancel",
    "agent.workflow.send",
    "agent.instruction.flush",
    "agent.workflow.create",
    "agent.workflow.cancel",
    "workflow.cancel",
    "job.report",
    "job.acknowledgeReport",
];

pub fn register(registry: &mut MethodRegistry, ctx: Arc<ReadContext>) -> Arc<ControlMethods> {
    let service = Arc::new(ControlMethods::new(registry.reads(ctx), Sources::default()));
    if let Some(feed) = &registry.feed {
        let _ = feed.control.set(Arc::downgrade(&service));
    }
    reads::install(registry, &service);
    for name in METHODS {
        if name == "agent.instruction.flush"
            && let Some(feed) = registry.feed.clone()
        {
            registry.register(name, move |_, params: Box<RawValue>| {
                let feed = feed.clone();
                async move {
                    let p = crate::server::writers::spawn(move || params::parse(name, &params))
                        .await
                        .map_err(|e| RpcError::new("INTERNAL_ERROR", e.to_string()))??;
                    feed.flush_rpc(p["sessionId"].as_str().expect("validated session").into())
                        .await
                }
            });
            continue;
        }
        let clients = registry.fleet_clients.clone();
        let service = service.clone();
        registry.register(name, move |_, params: Box<RawValue>| {
            let service = service.clone();
            let clients = clients.clone();
            async move {
                if name.starts_with("job.") {
                    return service.job_rpc(name, params).await;
                }
                crate::server::writers::spawn(move || {
                    let result = service.call(name, params.as_ref())?;
                    if name == "agent.workflow.create" {
                        clients.invalidate();
                    }
                    Ok(jsjson::Document(result))
                })
                .await
                .map_err(|e| RpcError::new("INTERNAL_ERROR", e.to_string()))?
                .map(jsjson::Document::into_value)
            }
        });
    }
    service
}

fn rpc(e: StoreError) -> RpcError {
    if let StoreError::Io(io) = &e
        && let Some(n) = io.raw_os_error()
    {
        let code = format!("{:?}", nix::errno::Errno::from_raw(n));
        return RpcError::new(code, io.to_string());
    }
    RpcError::new(e.code(), e.to_string())
}

pub struct ControlMethods {
    shared: Arc<Shared>,
    workflows: Mutex<reads::Workflows>,
    sends: Mutex<workflow::Index>,
    jobs: Arc<Mutex<Option<(JobControlPlane, Value)>>>,
    leases: Arc<Mutex<WorktreeLeaseManager>>,
    reports: Arc<dispatch::Reports>,
    #[cfg(test)]
    job_spawn: std::sync::OnceLock<Arc<crate::providers::claude::dispatch::Spawn>>,
    execution: std::sync::OnceLock<Arc<crate::runtime::exec::BrokerExecutionRuntime>>,
    preferences: Mutex<Preferences>,
    sources: Sources,
}
impl ControlMethods {
    pub fn for_state(ctx: Arc<ReadContext>, sources: Sources) -> Self {
        Self::new(Shared::new(ctx), sources)
    }
    fn new(shared: Arc<Shared>, sources: Sources) -> Self {
        let root = &shared.ctx.state_dir;
        let jobs = Arc::new(Mutex::new(None));
        Agents::link_control(&shared, &jobs);
        Self {
            reports: dispatch::Reports::new(&jobs),
            #[cfg(test)]
            job_spawn: Default::default(),
            execution: Default::default(),
            preferences: Mutex::default(),
            jobs,
            sends: Mutex::default(),
            workflows: Mutex::new(reads::Workflows::new(
                WorkflowStore::new(root, sources.clone())
                    .with_evidence(crate::store::strigoi::StrigoiStore::for_writes(&shared)),
            )),
            leases: Arc::new(Mutex::new(WorktreeLeaseManager::new(root, sources.clone()))),
            shared,
            sources,
        }
    }
    pub fn start(&self) -> Result<(), RpcError> {
        let mut live = self.jobs.lock();
        if live.is_some() {
            return Ok(());
        }
        let config = self.shared.config().map_err(rpc)?;
        let mut plane =
            JobControlPlane::new(&self.shared.ctx.state_dir, &config, self.sources.clone());
        plane.recover().map_err(rpc)?;
        let artifacts = crate::store::artifacts::ArtifactStore::new(&self.shared.ctx.state_dir);
        let report = plane
            .reconcile(&mut self.leases.lock(), &artifacts, &Default::default())
            .map_err(rpc)?;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            self.install(&mut plane, handle)?;
        }
        plane.scheduler.set_open(true);
        *live = Some((plane, report));
        Ok(())
    }
    pub fn shutdown(&self, reason: &str) {
        if let Some((plane, _)) = self.jobs.lock().as_mut() {
            plane.shutdown(reason)
        }
        self.reports.shutdown();
    }
    async fn job_rpc(self: Arc<Self>, name: &'static str, params: Box<RawValue>) -> MethodResult {
        let (mut value, task) = crate::server::writers::spawn(move || {
            self.job(name, params::parse(name, &params)?, true)
        })
        .await
        .map_err(|e| RpcError::new("INTERNAL_ERROR", e.to_string()))??;
        let _ = JOB_ORDER.try_with(std::cell::Cell::take);
        if let Some(task) = task
            && let Some(record) = task
                .await
                .map_err(|e| RpcError::new("INTERNAL_ERROR", e.to_string()))??
        {
            value["job"] = record;
        }
        Ok(value)
    }

    fn job(
        &self,
        name: &str,
        mut p: Value,
        asynchronous: bool,
    ) -> Result<(Value, Option<dispatch::Pump>), RpcError> {
        self.start()?;
        let mut live = self.jobs.lock();
        let (plane, _) = live.as_mut().expect("started");
        if asynchronous {
            plane.defer_dispatch();
        }
        if matches!(name, "job.submit" | "job.delegate") {
            if !plane.has_adapters() {
                self.install(
                    plane,
                    tokio::runtime::Handle::try_current()
                        .map_err(|e| RpcError::new("INTERNAL_ERROR", e.to_string()))?,
                )?;
            }
            if p.get("parentJobId").is_none() && p["request"].get("workerMode").is_none() {
                let enabled = self.preferences.lock().read(&self.shared.ctx.state_dir)?;
                p["request"]["workerMode"] = if enabled { "caveman" } else { "normal" }.into();
            }
        }
        let result = match name {
            "job.submit" => plane.submit(&p),
            "job.delegate" => plane.delegate(&p),
            "job.cancel" => {
                plane.cancel(p["jobId"].as_str().expect("job id"), p["reason"].as_str())
            }
            "job.report" => plane.report(&p["report"]),
            _ => plane.acknowledge(p["jobId"].as_str().expect("validated job id")),
        }
        .map_err(rpc)?;
        let task = if asynchronous {
            self.reports
                .launch(plane, &self.jobs, result["job"]["id"].as_str())?
        } else {
            None
        };
        Ok((result, task))
    }

    pub fn call(&self, name: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
        if !METHODS.contains(&name) {
            return Err(RpcError::new(
                "METHOD_NOT_FOUND",
                format!("Unknown method {name}"),
            ));
        }
        let p = params::parse(name, raw)?;
        if matches!(name, "agent.workflow.send" | "agent.instruction.flush") {
            let feed = self
                .shared
                .coordination
                .feed
                .get()
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| {
                    RpcError::new("METHOD_NOT_FOUND", "Instruction queue is unavailable")
                })?;
            if name == "agent.instruction.flush" {
                return feed
                    .flush_instructions(p["sessionId"].as_str().expect("validated session"))
                    .map(Value::Array);
            }
            return self.send(&p, &feed);
        }
        if name.starts_with("job.") {
            return self.job(name, p, false).map(|(value, _)| value);
        }
        let actor = p["actorSessionId"].as_str();
        let feed = self
            .shared
            .coordination
            .feed
            .get()
            .and_then(std::sync::Weak::upgrade);
        let _permit = if let (Some(actor), Some(feed)) = (actor, feed.as_ref()) {
            feed.mutation_permit(actor)?
        } else {
            None
        };
        let gate = crate::store::attention::authority(&self.shared.ctx.state_dir).map_err(rpc)?;
        let _owner = gate.lock();
        let model = Agents::new(self.shared.clone());
        if let Some(id) = actor {
            model.workflow_admission(id)?;
        }
        let mut workflows = self.workflows.lock();
        let store = &workflows.store;
        let result = if name == "agent.workflow.create" {
            // Like WorkflowService.create, take a fresh binding inside the
            // admitted operation. A grant may change during admission.
            let binding = self
                .shared
                .bindings
                .lock()
                .find_by_session_id(actor.expect("validated workflow owner"))
                .map_err(rpc)?;
            let binding = binding.ok_or_else(|| {
                RpcError::new(
                    "ACTOR_NOT_AUTHORIZED",
                    "Only a bound orchestrator can create workflows",
                )
            })?;
            let participants = WorkflowStore::participants(&p).map_err(rpc)?;
            for &id in &participants {
                if !model.workflow_target(&binding, id, Some(id) == actor)? {
                    return Err(RpcError::new(
                        "CAPABILITY_DENIED",
                        format!("Participant {id} is outside orchestrator scope"),
                    ));
                }
            }
            store.create(&p, &participants).map_err(rpc)
        } else {
            let reason = if actor.is_some() {
                "cancelled by owner orchestrator"
            } else {
                p["reason"].as_str().unwrap_or("cancelled by operator")
            };
            store
                .cancel(
                    p["runId"].as_str().expect("validated run id"),
                    actor,
                    reason,
                )
                .map_err(rpc)
        };
        // Hold the writer lock through fsync. A close error can still leave
        // a complete row, so discard the old projection on either outcome.
        workflows.invalidate();
        self.sends.lock().clear();
        result
    }
}

#[derive(Default)]
struct Preferences(Option<([i128; 5], bool)>);
impl Preferences {
    fn read(&mut self, root: &std::path::Path) -> Result<bool, RpcError> {
        use std::os::unix::fs::MetadataExt;
        let store = crate::store::worker_preferences::WorkerPreferenceStore::new(root);
        let stamp = || {
            std::fs::metadata(&store.path).ok().map(|m| {
                [
                    m.dev() as i128,
                    m.ino() as i128,
                    m.size() as i128,
                    m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
                    m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128,
                ]
            })
        };
        let before = stamp();
        if let Some((key, value)) = self.0
            && Some(key) == before
        {
            return Ok(value);
        }
        let value = store.get().map_err(rpc)?;
        self.0 = before
            .filter(|key| Some(*key) == stamp())
            .map(|key| (key, value));
        Ok(value)
    }
}

/// Use the binding service started by the session owner.
pub fn register_runtime(
    registry: &mut MethodRegistry,
    ctx: Arc<ReadContext>,
    bindings: Option<Arc<crate::nvim::NvimBindingService>>,
) {
    super::fleet_projects::register(registry, &ctx.state_dir);
    registry.register("nvim.bind", move |_, params: Box<RawValue>| {
        let bindings = bindings.clone();
        async move {
            let service = bindings.ok_or_else(|| {
                RpcError::new("METHOD_NOT_FOUND", "nvim binding registry is not available")
            })?;
            let p = params::parse("nvim.bind", &params)?;
            service
                .bind(&p)
                .await
                .map_err(|e| RpcError::new(e.code.unwrap_or("INTERNAL_ERROR"), e.message))
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn warm_agent_reads_follow_writes_and_keep_the_startup_reconciliation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let ctx = Arc::new(ReadContext {
            state_dir: root.into(),
        });
        let mut registry = MethodRegistry::broker(None, || 0);
        let service = register(&mut registry, ctx.clone());
        let reads = Agents::new(registry.reads(ctx));
        let jobs = jsjson::parse(include_str!("../../tests/oracles/p2-jobs/jobs.json")).unwrap();
        let workflows =
            jsjson::parse(include_str!("../../tests/oracles/p2-jobs/workflows.json")).unwrap();
        for f in [&jobs, &workflows] {
            for item in f["before"].as_array().unwrap() {
                let path = root.join(item["path"].as_str().unwrap());
                if let Some(body) = item["body"].as_str() {
                    fs::write(path, body).unwrap()
                } else {
                    fs::create_dir(path).unwrap()
                }
            }
        }
        let empty = json!({});
        let report = &jobs["calls"][3]["params"];
        let ack = &jobs["calls"][5]["params"];
        assert_eq!(
            reads.job(ack).unwrap()["record"]["lifecycle"]["status"],
            "interrupted"
        );
        assert_eq!(reads.runs(&empty).unwrap().as_array().unwrap().len(), 1);
        assert_eq!(reads.reports(&empty).unwrap(), json!([]));
        service.start().unwrap();
        let reconciliation = reads.reconciliation(&empty).unwrap();
        let raw = RawValue::from_string(jsjson::stringify(report).unwrap()).unwrap();
        service.call("job.report", &raw).unwrap();
        assert_eq!(
            reads.job(ack).unwrap()["record"]["lifecycle"]["status"],
            "settled"
        );
        assert_eq!(reads.reports(&empty).unwrap()[0]["state"], "pending");
        service.call("job.acknowledgeReport", ack).unwrap();
        assert_eq!(reads.reports(&empty).unwrap()[0]["state"], "delivered");
        assert_eq!(reads.reconciliation(&empty).unwrap(), reconciliation);
        let params = &workflows["calls"][0]["params"];
        let run = service.call("agent.workflow.create", params).unwrap();
        assert_eq!(reads.runs(&empty).unwrap()[1], run);
        service
            .call("workflow.cancel", &json!({"runId":run["id"]}))
            .unwrap();
        assert_eq!(
            reads.participant_runs(params).unwrap()[1]["status"],
            "cancelled"
        );
    }
}
