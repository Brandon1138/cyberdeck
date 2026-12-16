//! Session and Fleet handlers. R1 owns broker.status and obtains the live count from
//! the same recovered registry that serves session.list.
pub mod core;
mod display_order;
mod params;
mod retirement;
mod start_params;
mod write;
mod write_params;
pub(crate) use retirement::controller_id;
pub use retirement::{compact_catalog_on_startup, recover_catalog_on_startup};
pub use write::WRITE_METHODS;
use write::Writers;
#[cfg(test)]
mod socket_tests;
mod subscriptions;

use crate::methods::RequestParams;
use crate::projection::{
    context::ReadContext,
    sessions::Sessions,
    shared::{Cache, Shared},
};
use crate::protocol::{MethodResult, RpcError};
use crate::server::{Connection, MethodRegistry};
use crate::store::{SessionStore, StoreError};
pub(super) use params::Schema;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use subscriptions::Client;
pub(crate) use subscriptions::Clients;
use tokio::sync::OnceCell;

/// Recorder open failed. Reuse the shadow projection on this registry's stores.
pub(super) fn register_activity_fallback(registry: &mut MethodRegistry, stores: Arc<Shared>) {
    install(registry, stores, OnceCell::new(), None, |method| {
        super::activity::READ_METHODS.contains(&method)
    });
}

#[cfg(test)]
fn register_loaded(registry: &mut MethodRegistry, sessions: Arc<Sessions>) {
    let catalog = SessionStore::new(&sessions.shared.ctx.state_dir);
    register_loaded_with_catalog(registry, sessions, catalog)
}

pub fn register_loaded_with_catalog(
    registry: &mut MethodRegistry,
    sessions: Arc<Sessions>,
    catalog: SessionStore,
) {
    assert_eq!(
        catalog.state_dir(),
        sessions.shared.ctx.state_dir,
        "mixed catalog roots"
    );
    // Writable startup installs activity routes after recorder reconciliation.
    install(
        registry,
        sessions.shared.clone(),
        OnceCell::new_with(Some(sessions)),
        Some(Arc::new(Writers::new(catalog, registry.feed.clone()))),
        |method| !super::activity::READ_METHODS.contains(&method),
    );
}

pub fn register(registry: &mut MethodRegistry, ctx: Arc<ReadContext>) {
    let stores = registry.reads(ctx);
    let catalog = SessionStore::new(&stores.ctx.state_dir);
    install(
        registry,
        stores,
        OnceCell::new(),
        Some(Arc::new(Writers::new(catalog, registry.feed.clone()))),
        |_| true,
    );
}

pub fn register_loaded_shadow(registry: &mut MethodRegistry, sessions: Arc<Sessions>) {
    install(
        registry,
        sessions.shared.clone(),
        OnceCell::new_with(Some(sessions)),
        None,
        |_| true,
    );
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, RpcError> + Send + 'static,
) -> Result<T, RpcError> {
    crate::server::writers::spawn(work)
        .await
        .map_err(|_| RpcError::new("INTERNAL_ERROR", "Request failed"))?
}

mod routes;
use routes::install;

/// One connection's retained Fleet generation and subscription flags.
#[derive(Clone)]
pub struct Model {
    sessions: Arc<Sessions>,
    client: Arc<Client>,
    writers: Option<Arc<Writers>>,
}
impl Model {
    /// Explicit read-only shadow for Phase 1 direct callers.
    pub fn new(sessions: Arc<Sessions>) -> Self {
        Self {
            sessions,
            client: Arc::default(),
            writers: None,
        }
    }

    /// Direct writable dispatcher. Clone this model to share its writer queues.
    pub fn writable(sessions: Arc<Sessions>) -> Self {
        sessions.enable_writes();
        let writers = Some(Arc::new(Writers::new(
            SessionStore::new(&sessions.shared.ctx.state_dir),
            None,
        )));
        Self {
            writers,
            ..Self::new(sessions)
        }
    }
    fn session(&self, id: &str) -> Result<Arc<Value>, RpcError> {
        if let Some(core) = self.writers.as_ref().and_then(|w| w.live()) {
            return core
                .registry()
                .session(id)
                .map(|s| Arc::new(s.lock().record.clone()))
                .map_err(core::rpc);
        }
        self.sessions
            .record_arc(id)
            .map_err(store_error)?
            .ok_or_else(|| {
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
        StoreError::Changed(_)
        | StoreError::Invalid("ACTIVITY_SESSION_CAPTURE_UNAVAILABLE")
        | StoreError::Record { .. } => "INTERNAL_ERROR".into(),
        _ => error.code().into(),
    };
    RpcError::new(code, error.to_string())
}

macro_rules! routes {
    ($($name:literal => $handler:ident),+ $(,)?)=>{
        pub const METHODS:&[&str]=&[$($name),+];
        pub fn handle<RawValue:RequestParams+?Sized>(model:&Model,method:&str,params:&RawValue)->MethodResult {
            if let Some(writers)=&model.writers && (WRITE_METHODS.contains(&method) || method=="fleet.reattach") {
                return writers.dispatch(model,method,params);
            }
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

fn list(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model.sessions.list().map_err(store_error)
}
fn snapshot<RawValue: RequestParams + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    let p = Schema::Snapshot.parse(params)?;
    model.session(&p.id)?;
    if let Some(core) = model.writers.as_ref().and_then(|w| w.live()) {
        use base64::{Engine, engine::general_purpose::STANDARD};
        return Ok(
            json!({"data":STANDARD.encode(core.registry().snapshot(&p.id).map_err(core::rpc)?)}),
        );
    }
    Ok(json!({"data":""}))
}
fn launch_record<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    let p = Schema::Session.parse(params)?;
    let record = model.session(&p.id)?;
    Ok(
        json!({"sessionId":p.id,"provider":record["provider"],"launchRecord":record["launchRecord"]}),
    )
}
fn thread_read<RawValue: RequestParams + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
    let p = Schema::Thread.parse(params)?;
    model.session(&p.id)?;
    model
        .sessions
        .thread_page(Some(&p.id), p.after, p.limit)
        .map_err(store_error)
}
fn thread_changes<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    let p = Schema::Changes.parse(params)?;
    model
        .sessions
        .thread_page(None, p.after, p.limit)
        .map_err(store_error)
}
fn fleet_snapshot<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    Ok(fleet_reply(model, params)?())
}
fn fleet_reply<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> Result<impl FnOnce() -> Value + use<RawValue>, RpcError> {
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
    let reply = model
        .sessions
        .fleet_reply(p.version.as_deref(), &mut model.client.retained.lock())
        .map_err(store_error)?;
    let timing = p.timing.then(|| json!({"handlerStartedAtMs":epoch.as_secs_f64()*1000.0,"projectionMs":started.elapsed().as_secs_f64()*1000.0}));
    Ok(move || {
        let mut reply = reply.into_value();
        if let Some(timing) = timing {
            reply["timing"] = timing;
        }
        reply
    })
}
fn fleet_subscribe(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model.client.fleet(true);
    Ok(json!({"subscribed":true}))
}
fn fleet_unsubscribe(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model.client.fleet(false);
    Ok(json!({"subscribed":false}))
}
fn preferences(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| json!(p.profiles))
        .map_err(store_error)
}
fn folders(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| json!(p.folders))
        .map_err(store_error)
}
fn nvim(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| json!(p.enabled))
        .map_err(store_error)
}
fn projects(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| json!(p.list_projects()))
        .map_err(store_error)
}
fn visit(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model
        .sessions
        .preferences(|p| p.visit.clone())
        .map_err(store_error)
}
fn ownership(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model.sessions.ownership().map_err(store_error)
}
fn coordination(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model.sessions.worker_coordination().map_err(store_error)
}
fn reattach<RawValue: RequestParams + ?Sized>(model: &Model, params: &RawValue) -> MethodResult {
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

fn local_snapshot<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    Ok(local_reply(model, params)?())
}
fn local_reply<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> Result<impl FnOnce() -> Value + use<RawValue>, RpcError> {
    Schema::Local.parse(params)?;
    model
        .sessions
        .local_reply(model.sessions.cursor())
        .map_err(store_error)
}
fn local_subscribe<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    Schema::Local.parse(params)?;
    model.client.local(true);
    model
        .sessions
        .local_snapshot(model.sessions.cursor())
        .map_err(store_error)
}
fn local_unsubscribe<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    Schema::Local.parse(params)?;
    model.client.local(false);
    Ok(json!({"schemaVersion":1,"subscribed":false}))
}
fn activity_health(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model.sessions.activity(None).map_err(store_error)
}
fn activity_read<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    let p = Schema::Activity.parse(params)?;
    model
        .sessions
        .activity(Some((&p.id, false, p.after, p.limit)))
        .map_err(store_error)
}
fn activity_session<RawValue: RequestParams + ?Sized>(
    model: &Model,
    params: &RawValue,
) -> MethodResult {
    let p = Schema::ActivitySession.parse(params)?;
    model
        .sessions
        .activity(Some((&p.id, true, p.after, p.limit)))
        .map_err(store_error)
}
fn execution_health(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model.sessions.execution_health().map_err(store_error)
}
fn telemetry_health(model: &Model, _: &(impl RequestParams + ?Sized)) -> MethodResult {
    model.sessions.telemetry_health().map_err(store_error)
}
