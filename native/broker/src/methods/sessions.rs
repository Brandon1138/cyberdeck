//! Phase 1 handlers. R1 owns broker.status and obtains the live count from
//! the same recovered registry that serves session.list.
mod params;
#[cfg(test)]
mod socket_tests;
mod subscriptions;

use crate::BrokerError;
use crate::paths::AppPaths;
use crate::projection::{context::ReadContext, sessions::Sessions};
use crate::protocol::{MethodResult, RpcError};
use crate::server::{Connection, MethodRegistry};
use crate::store::StoreError;
use params::Schema;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use subscriptions::{Client, Clients};
use tokio::sync::OnceCell;

pub(crate) fn for_state(
    paths: &AppPaths,
    ceiling: Option<u64>,
) -> Result<MethodRegistry, BrokerError> {
    let ctx = Arc::new(ReadContext {
        state_dir: paths.app_state_directory.clone(),
    });
    // Before listen under R1's startup lock, with no RPC tasks to block.
    let sessions = Arc::new(Sessions::open(ctx.clone()).map_err(std::io::Error::other)?);
    let status = sessions.clone();
    let mut registry = MethodRegistry::broker(ceiling, move || status.active_workers());
    install(&mut registry, ctx, OnceCell::new_with(Some(sessions)));
    Ok(registry)
}

/// For composition with an existing registry. The standalone R1 entry above
/// preloads the same cell to provide the worker-count callback before listen.
pub fn register(registry: &mut MethodRegistry, ctx: Arc<ReadContext>) {
    install(registry, ctx, OnceCell::new());
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, RpcError> + Send + 'static,
) -> Result<T, RpcError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| RpcError::new("INTERNAL_ERROR", "Request failed"))?
}

fn install(registry: &mut MethodRegistry, ctx: Arc<ReadContext>, initial: OnceCell<Arc<Sessions>>) {
    let shared = Arc::new(initial);
    let clients = Clients::default();
    for &method in METHODS {
        let shared = shared.clone();
        let clients = clients.clone();
        let ctx = ctx.clone();
        registry.register(method, move |connection: Connection, params| {
            let shared = shared.clone();
            let clients = clients.clone();
            let ctx = ctx.clone();
            async move {
                let sessions = shared
                    .get_or_try_init(|| {
                        blocking(move || Sessions::open(ctx).map(Arc::new).map_err(store_error))
                    })
                    .await?;
                let model = if matches!(
                    method,
                    "fleet.snapshot" | "fleet.subscribe" | "fleet.unsubscribe"
                ) || method.starts_with("local.worker.v1.")
                {
                    clients.model(sessions.clone(), connection)
                } else {
                    Model::new(sessions.clone())
                };
                blocking(move || handle(&model, method, &params)).await
            }
        });
    }
}

/// One connection's retained Fleet generation and subscription flags.
#[derive(Clone)]
pub struct Model {
    sessions: Arc<Sessions>,
    client: Arc<Client>,
}
impl Model {
    pub fn new(sessions: Arc<Sessions>) -> Self {
        Self {
            sessions,
            client: Arc::default(),
        }
    }

    fn session(&self, id: &str) -> Result<&Value, RpcError> {
        self.sessions.record(id).ok_or_else(|| {
            RpcError::new("SESSION_NOT_FOUND", format!("Session {id} was not found"))
        })
    }
}

fn store_error(error: StoreError) -> RpcError {
    let code = match &error {
        StoreError::Io(e) => e
            .raw_os_error()
            .map(|n| format!("{:?}", nix::errno::Errno::from_raw(n)))
            .unwrap_or_else(|| "INTERNAL_ERROR".into()),
        StoreError::Invalid("ACTIVITY_SESSION_CAPTURE_UNAVAILABLE") | StoreError::Record { .. } => {
            "INTERNAL_ERROR".into()
        }
        _ => error.code().into(),
    };
    RpcError::new(code, error.to_string())
}

// Keep direct callers and the router on one method table. The R1 fix hands
// us Box<serde_json::value::RawValue>. Serialize accepts both borrowed raw
// JSON and the parsed Value on the pre-fix spine. Only schemas consume it.
macro_rules! routes {
    ($($name:literal => $handler:ident),+ $(,)?)=>{
        pub const METHODS:&[&str]=&[$($name),+];
        pub fn handle<RawValue:Serialize+?Sized>(model:&Model,method:&str,params:&RawValue)->MethodResult {
            match method {
                $($name=>$handler(model,params),)+
                _=>Err(RpcError::new("METHOD_NOT_FOUND",format!("Unknown method {method}"))),
            }
        }
    };
}

routes! {
    "session.list"=>list,
    "session.launchRecord"=>launch_record,
    "session.snapshot"=>snapshot,
    "thread.list"=>list,
    "thread.read"=>thread_read,
    "thread.changes"=>thread_changes,
    "fleet.snapshot"=>fleet_snapshot,
    "fleet.subscribe"=>fleet_subscribe,
    "fleet.unsubscribe"=>fleet_unsubscribe,
    "fleet.preferences"=>preferences,
    "fleet.folderDispositions"=>folders,
    "fleet.nvimLayout"=>nvim,
    "fleet.orchestratorOwnership"=>ownership,
    "fleet.projects"=>projects,
    "fleet.visit"=>visit,
    "fleet.workerCoordination"=>coordination,
    "fleet.reattach"=>reattach,
    "local.worker.v1.snapshot"=>local_snapshot,
    "local.worker.v1.subscribe"=>local_subscribe,
    "local.worker.v1.unsubscribe"=>local_unsubscribe,
    "activity.health"=>activity_health,
    "activity.read"=>activity_read,
    "activity.readSession"=>activity_session,
    "execution.health"=>execution_health,
    "telemetry.health"=>telemetry_health,
}

fn list(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    Ok(model.sessions.list())
}
fn snapshot<RawValue: Serialize + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    let p = Schema::Snapshot.parse(params)?;
    model.session(&p.id)?;
    // PTY replay belongs to a running generation, never a recovered process.
    Ok(json!({"data":""}))
}
fn launch_record<RawValue: Serialize + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    let p = Schema::Session.parse(params)?;
    let record = model.session(&p.id)?;
    Ok(
        json!({"sessionId":p.id,"provider":record["provider"],"launchRecord":record["launchRecord"]}),
    )
}
fn thread_read<RawValue: Serialize + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    let p = Schema::Thread.parse(params)?;
    model.session(&p.id)?;
    model
        .sessions
        .thread_page(Some(&p.id), p.after, p.limit)
        .map_err(store_error)
}
fn thread_changes<RawValue: Serialize + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    let p = Schema::Changes.parse(params)?;
    model
        .sessions
        .thread_page(None, p.after, p.limit)
        .map_err(store_error)
}
fn fleet_snapshot<RawValue: Serialize + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    let p = Schema::Fleet.parse(params)?;
    let _reader = model
        .sessions
        .fleet_readers
        .try_acquire()
        .map_err(|_| RpcError::new("INTERNAL_ERROR", "Too many pending Fleet readers"))?;
    let started = Instant::now();
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut reply = model
        .sessions
        .fleet_snapshot(p.version.as_deref(), &mut model.client.retained.lock())
        .map_err(store_error)?;
    if p.timing {
        reply["timing"] = json!({"handlerStartedAtMs":epoch.as_secs_f64()*1000.0,"projectionMs":started.elapsed().as_secs_f64()*1000.0});
    }
    Ok(reply)
}
fn fleet_subscribe(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model.client.fleet(true);
    Ok(json!({"subscribed":true}))
}
fn fleet_unsubscribe(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model.client.fleet(false);
    Ok(json!({"subscribed":false}))
}
fn preferences(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| json!(p.profiles))
        .map_err(store_error)
}
fn folders(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| json!(p.folders))
        .map_err(store_error)
}
fn nvim(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| json!(p.enabled))
        .map_err(store_error)
}
fn projects(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| json!(p.list_projects()))
        .map_err(store_error)
}
fn visit(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| p.visit.clone())
        .map_err(store_error)
}
fn ownership(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    Ok(model.sessions.ownership())
}
fn coordination(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model.sessions.worker_coordination().map_err(store_error)
}
fn reattach<RawValue: Serialize + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    let p = Schema::Reattach.parse(params)?;
    model
        .sessions
        .reattach(&p.id)
        .map_err(store_error)?
        .ok_or_else(|| {
            RpcError::new(
                "METHOD_NOT_FOUND",
                "fleet.reattach stale clear not implemented in rust broker",
            )
        })
}

fn local_snapshot<RawValue: Serialize + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    Schema::Local.parse(params)?;
    model
        .sessions
        .local_snapshot(model.sessions.cursor())
        .map_err(store_error)
}
fn local_subscribe<RawValue: Serialize + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    Schema::Local.parse(params)?;
    model.client.local(true);
    model
        .sessions
        .local_snapshot(model.sessions.cursor())
        .map_err(store_error)
}
fn local_unsubscribe<RawValue: Serialize + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    Schema::Local.parse(params)?;
    model.client.local(false);
    Ok(json!({"schemaVersion":1,"subscribed":false}))
}
fn activity_health(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model.sessions.activity(None).map_err(store_error)
}
fn activity_read<RawValue: Serialize + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    let p = Schema::Activity.parse(params)?;
    model
        .sessions
        .activity(Some((&p.id, false, p.after, p.limit)))
        .map_err(store_error)
}
fn activity_session<RawValue: Serialize + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    let p = Schema::ActivitySession.parse(params)?;
    model
        .sessions
        .activity(Some((&p.id, true, p.after, p.limit)))
        .map_err(store_error)
}
fn execution_health(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    model.sessions.execution_health().map_err(store_error)
}
fn telemetry_health(model: &Model, _: &(impl Serialize + ?Sized)) -> MethodResult {
    Ok(model.sessions.telemetry_health())
}
