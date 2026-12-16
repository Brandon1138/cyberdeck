//! Writable read paths share the writer's locks. Shadow registration and
//! standalone Agents callers continue to use their immutable projections.
use super::*;
use crate::{
    methods::{
        agents::params::parse_writable,
        health::{cache_read, small},
    },
    projection::shared::Cache,
    server::Connection,
};

pub(super) fn install(registry: &mut MethodRegistry, service: &Arc<ControlMethods>) {
    for name in [
        "job.list",
        "job.reportBacks",
        "control.queue",
        "control.budget",
        "control.reconciliation",
    ] {
        let control = service.clone();
        registry.wrap_read(name, move |fallback| {
            Box::new(move |conn: Connection, params: Box<RawValue>| {
                let answer = control.live_read(name);
                let fallback = fallback.clone();
                async move {
                    match answer {
                        Some(value) => Ok(value),
                        None => fallback.call(conn, params).await,
                    }
                }
            })
        });
        // Before recovery there is only the immutable startup projection.
        // Never reuse it once start() has installed the live plane.
        let control = service.clone();
        cache_read(registry, name, move || {
            control
                .jobs
                .try_lock()?
                .is_none()
                .then(|| [control.shared.generation(Cache::Config), 0])
        });
    }
    for name in ["workflow.list", "agent.workflow.list"] {
        let service = service.clone();
        registry.wrap_read(name, move |_| {
            Box::new(move |_, params: Box<RawValue>| {
                let service = service.clone();
                async move {
                    if params.get().len() <= 512
                        && let Some(workflows) = service.workflows.try_lock()
                        && let Some(projection) = &workflows.current
                        && projection.small
                    {
                        return projection.list(name, &params);
                    }
                    tokio::task::spawn_blocking(move || {
                        // Validate before touching the log even on a cold miss.
                        let p = parse_writable(name, params.as_ref())?;
                        let projection = service.workflows.lock().projection()?;
                        Ok(projection.select(&p))
                    })
                    .await
                    .map_err(|e| RpcError::new("INTERNAL_ERROR", e.to_string()))?
                }
            })
        });
    }
}

impl ControlMethods {
    fn live_read(&self, name: &str) -> Option<Value> {
        // Never wait behind a durability operation on the reactor. Leave
        // large replies and populated scheduler scans to the blocking pool.
        let live = self.jobs.try_lock()?;
        let (plane, report) = live.as_ref()?;
        match name {
            "control.reconciliation" if small(report) => Some(report.clone()),
            _ if plane.entries().len() > 4 => None,
            "job.list" if plane.entries().all(small) => Some(Value::Array(
                plane.entries().map(JobControlPlane::project).collect(),
            )),
            "job.reportBacks"
                if plane
                    .entries()
                    .filter_map(|j| j.get("reportBack"))
                    .all(small) =>
            {
                Some(Value::Array(plane.report_backs()))
            }
            _ if plane.entries().len() != 0 => None,
            "control.queue" => Some(plane.scheduler.snapshot()),
            "control.budget" => Some(plane.budgets.report()),
            _ => None,
        }
    }
}

pub(super) struct Workflows {
    pub store: WorkflowStore,
    current: Option<Arc<Runs>>,
}

impl Workflows {
    pub fn new(store: WorkflowStore) -> Self {
        Self {
            store,
            current: None,
        }
    }

    pub fn invalidate(&mut self) {
        self.current = None;
    }

    fn projection(&mut self) -> Result<Arc<Runs>, RpcError> {
        if let Some(runs) = &self.current {
            return Ok(runs.clone());
        }
        let rows = Value::Array(self.store.runs().map_err(rpc)?.into_values().collect());
        let runs = Arc::new(Runs {
            small: small(&rows),
            rows,
        });
        self.current = Some(runs.clone());
        Ok(runs)
    }
}

struct Runs {
    small: bool,
    rows: Value,
}
impl Runs {
    fn list(&self, name: &str, params: &RawValue) -> MethodResult {
        Ok(self.select(&parse_writable(name, params)?))
    }

    fn select(&self, p: &Value) -> Value {
        let Some(actor) = p.get("actorSessionId") else {
            return self.rows.clone();
        };
        Value::Array(
            self.rows
                .as_array()
                .expect("runs array")
                .iter()
                .filter(|row| {
                    row["participantSessionIds"]
                        .as_array()
                        .is_some_and(|ids| ids.contains(actor))
                })
                .cloned()
                .collect(),
        )
    }
}
