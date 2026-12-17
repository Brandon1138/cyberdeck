//! Fleet grant controls and the separate agent peer-creation policy.
mod directory;
pub(crate) mod manager;
mod observers;
mod params;
mod peer;
mod replay;
mod stop;

use super::RequestParams;
use crate::{
    jsjson,
    projection::{
        context::ReadContext,
        sessions::Sessions,
        shared::{Cache, Shared},
    },
    protocol::{MethodResult, RpcError},
    server::MethodRegistry,
    store::{
        OrchestratorStore, StoreError, orchestrator_grants::orchestrator_key,
        worker_preferences::WorkerPreferenceStore,
    },
};
pub use directory::OrchestratorControllerDirectory;
use parking_lot::Mutex;
use serde_json::{Value, json, value::RawValue};
use std::{collections::HashMap, sync::Arc};
use time::OffsetDateTime;
use uuid::Uuid;

const METHODS: [&str; 5] = [
    "orchestrator.fableWorkers",
    "orchestrator.peerCreate",
    "orchestrator.cavemanWorkers",
    "orchestrator.reset",
    "agent.orchestrator.create",
];

// Released when the reply is ready for the single connection writer. If
// the waiter disconnected during a successful blocking call, dropping its
// result still signals the other subscribers. Clients coalesce for 100 ms.
struct FleetReply(Arc<Shared>);

impl Drop for FleetReply {
    fn drop(&mut self) {
        if let Some(invalidate) = self.0.fleet_invalidate.get() {
            invalidate();
        }
    }
}

async fn dispatch(
    model: Arc<Orchestrators<Arc<Sessions>>>,
    name: &'static str,
    params: Box<RawValue>,
) -> MethodResult {
    crate::server::writers::spawn(move || {
        model.call(name, params.as_ref()).map(|result| {
            // The matching suffixes in server.ts for this fixed set of five routes.
            let notify = matches!(
                name,
                "orchestrator.reset" | "orchestrator.peerCreate" | "agent.orchestrator.create"
            )
            .then(|| FleetReply(model.shared.clone()));
            (jsjson::Document(result), notify)
        })
    })
    .await
    .map_err(internal)?
    .map(|(reply, _notify)| reply.into_value())
}

pub fn register(registry: &mut MethodRegistry, ctx: Arc<ReadContext>, sessions: Arc<Sessions>) {
    let model = Arc::new(Orchestrators::from_shared(registry.reads(ctx), sessions));
    for name in METHODS
        .into_iter()
        .filter(|name| *name != "agent.orchestrator.create")
    {
        let model = model.clone();
        registry.register(name, move |_, params| dispatch(model.clone(), name, params));
    }
}

/// Injection point for the broker's shared queue, never a second writer.
pub trait LaunchInstructions: Send + Sync {
    fn prepare_launch(
        &self,
        actor: &str,
        target: &Value,
        message: &str,
        id: &str,
        native: bool,
    ) -> Result<(), RpcError>;
    fn flush(&self, target: &str) -> Result<(), RpcError>;
    fn receipt(&self, target: &str, id: &str) -> Result<Option<Value>, RpcError>;
}

/// Phase 3 prepares a session outside binding authority and starts the
/// process only after activation has been durably recorded.
pub trait Runtime: Send + Sync {
    fn session(&self, id: &str) -> Result<Option<Arc<Value>>, RpcError>;

    fn launch_peer(
        &self,
        _p: &Value,
        _depth: u64,
        _instruction: Option<&str>,
    ) -> Option<Result<(Value, Value), RpcError>> {
        None
    }

    // Optional additional fence for injected runtime adapters.
    fn resident_frozen(&self, _actor: &str, _incarnation: u64, _generation: u64) -> bool {
        false
    }

    fn instructions(&self) -> Option<&dyn LaunchInstructions> {
        None
    }

    fn prepare(&self, request: &Value) -> MethodResult {
        let provider = text(&request["provider"]);
        Err(RpcError::new(
            "PROVIDER_NOT_REGISTERED",
            format!("Provider {provider} is not registered for interactive sessions"),
        ))
    }

    fn spawn(&self, _session: &Value, _binding: &Value) -> Result<(), RpcError> {
        Err(internal("Provider launch unavailable"))
    }

    fn now(&self) -> String {
        let fmt = time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        );
        OffsetDateTime::now_utc()
            .format(fmt)
            .expect("UTC timestamp")
    }
    fn uuid(&self) -> String {
        Uuid::new_v4().to_string()
    }
}

impl Runtime for Arc<Sessions> {
    fn instructions(&self) -> Option<&dyn LaunchInstructions> {
        observers::feed(&self.shared).map(|_| self as &dyn LaunchInstructions)
    }

    fn session(&self, id: &str) -> Result<Option<Arc<Value>>, RpcError> {
        self.binding_record(id).map_err(store_error)
    }
}

pub struct Orchestrators<R> {
    runtime: R,
    shared: Arc<Shared>,
    preferences: Mutex<WorkerPreferenceStore>,
    creators: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    replays: Mutex<replay::Replays>,
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn internal(error: impl ToString) -> RpcError {
    RpcError::new("INTERNAL_ERROR", error.to_string())
}
fn store_error(error: StoreError) -> RpcError {
    let message = error.to_string();
    let code = match error.code() {
        "STORE_CORRUPT" if message.starts_with("[\n") => "INVALID_REQUEST",
        code if code.starts_with("STRIGOI_") => code,
        code if code.starts_with('E') && matches!(error, StoreError::Diagnostic { .. }) => code,
        _ => "INTERNAL_ERROR",
    };
    RpcError::new(code, message)
}

impl<R: Runtime> Orchestrators<R> {
    pub fn new(ctx: Arc<ReadContext>, runtime: R) -> Self {
        Self::from_shared(Shared::new(ctx), runtime)
    }
    pub(crate) fn from_shared(shared: Arc<Shared>, runtime: R) -> Self {
        let preferences = Mutex::new(WorkerPreferenceStore::new(&shared.ctx.state_dir));
        Self {
            runtime,
            shared,
            preferences,
            creators: Mutex::default(),
            replays: Mutex::default(),
        }
    }

    pub fn call(&self, method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
        let p = params::parse(method, raw)?;
        match method {
            "orchestrator.cavemanWorkers" => self.caveman(&p),
            "orchestrator.reset" => self.reset(&p, false, |b| self.removed(b)),
            "orchestrator.fableWorkers" => self.toggle(&p, "worker.start.fable"),
            "orchestrator.peerCreate" => self.toggle(&p, "orchestrator.create"),
            "agent.orchestrator.create" => self.create(&p),
            _ => Err(RpcError::new(
                "METHOD_NOT_FOUND",
                format!("Unknown method {method}"),
            )),
        }
    }

    fn caveman(&self, p: &Value) -> MethodResult {
        let mut store = self.preferences.lock();
        let current = store.get().map_err(store_error)?;
        let enabled = p["enabled"].as_bool().unwrap_or(current);
        if enabled != current {
            store
                .set(enabled, &self.runtime.uuid(), &self.runtime.now())
                .map_err(store_error)?;
        }
        Ok(json!({"scope":"box","enabled":enabled}))
    }

    fn toggle(&self, p: &Value, capability: &str) -> MethodResult {
        OrchestratorStore::with_binding_authority(&self.shared.ctx.state_dir, || {
            self.toggle_locked(&mut self.shared.bindings.lock(), p, capability)
        })
        .map_err(store_error)?
    }

    fn toggle_locked(
        &self,
        store: &mut OrchestratorStore,
        p: &Value,
        capability: &str,
    ) -> MethodResult {
        let (key, binding) = target(store, p, false)?;
        let requested = p["enabled"].as_bool();
        let Some(mut binding) = binding else {
            if requested.is_some() {
                return Err(RpcError::new(
                    "ORCHESTRATOR_NOT_CONFIGURED",
                    format!(
                        "No orchestrator binding exists for {key}; choose an orchestrator first"
                    ),
                ));
            }
            return Ok(json!({"key":key,"configured":false,"enabled":false}));
        };
        let caps = binding["grant"]["capabilities"]
            .as_array_mut()
            .expect("validated grant");
        let current = caps.iter().any(|entry| entry == capability);
        let enabled = requested.unwrap_or(current);
        if current != enabled {
            if enabled {
                caps.push(capability.into());
            } else {
                caps.retain(|entry| entry != capability);
            }
            binding["updatedAt"] = self.runtime.now().into();
            if binding["kind"] == "resident" {
                let mut state = store.resident_state().map_err(store_error)?;
                if state["activeBinding"]["sessionId"] != binding["sessionId"] {
                    return Err(internal("STRIGOI_STALE_INCARNATION"));
                }
                let expected = state["revision"].as_u64().expect("resident revision");
                let mutation = format!("grant:{}", self.runtime.uuid());
                state["revision"] = (expected + 1).into();
                state["updatedAt"] = binding["updatedAt"].clone();
                state["activeBinding"] = binding.clone();
                self.resident_grant(expected, &mutation, &state)?;
            } else {
                store.put(&binding).map_err(store_error)?;
            }
            self.shared.invalidate(Cache::Catalog);
        }
        Ok(json!({"key":key,"configured":true,"enabled":enabled,"sessionId":binding["sessionId"]}))
    }

    fn resident_grant(&self, expected: u64, mutation: &str, next: &Value) -> Result<(), RpcError> {
        crate::store::strigoi::StrigoiStore::new(&self.shared.ctx.state_dir)
            .compare_and_swap(expected, mutation, next)
            .map(drop)
            .map_err(store_error)
    }

    /// Final ordinary binding step in session.delete, after its terminal check.
    pub fn reset_session_binding(&self, session_id: &str) -> MethodResult {
        self.reset_session_binding_observed(session_id, |b| self.removed(b))
    }

    pub(crate) fn reset_session_binding_observed(
        &self,
        id: &str,
        removed: impl FnOnce(&Value) -> Result<(), RpcError>,
    ) -> MethodResult {
        self.reset(&json!({"sessionId":id}), true, removed)
    }

    fn reset(
        &self,
        p: &Value,
        deleting: bool,
        removed: impl FnOnce(&Value) -> Result<(), RpcError>,
    ) -> MethodResult {
        let gate = OrchestratorStore::authority(&self.shared.ctx.state_dir).map_err(store_error)?;
        let _owner = gate.lock();
        let mut store = self.shared.bindings.lock();
        let (key, binding) = target(&mut store, p, deleting)?;
        let Some(binding) = binding else {
            return Ok(if deleting {
                json!({"reset":false})
            } else {
                json!({"key":key,"reset":false})
            });
        };
        if binding["kind"] == "resident" {
            return Err(internal(
                "STRIGOI_EVIDENCE_REFERENCED: use strigoi disable; retained continuity cannot be reset",
            ));
        }
        let id = text(&binding["sessionId"]);
        if !deleting
            && self.runtime.session(id)?.is_some_and(|s| {
                matches!(s["executionState"].as_str(), Some("active" | "starting"))
            })
        {
            return Err(RpcError::new(
                "ORCHESTRATOR_ACTIVE_RESET_REFUSED",
                format!(
                    "Orchestrator {id} is active; run `cyberdeck stop {id}` before resetting its binding"
                ),
            ));
        }
        store
            .reset(&key, &self.runtime.now())
            .map_err(store_error)?;
        drop(store);
        self.shared.invalidate(Cache::Catalog);
        removed(&binding)?;
        Ok(if deleting {
            json!({"reset":true,"key":key})
        } else {
            json!({"key":key,"reset":true,"sessionId":id})
        })
    }
}

fn target(
    store: &mut OrchestratorStore,
    p: &Value,
    deleting: bool,
) -> Result<(String, Option<Value>), RpcError> {
    let key = orchestrator_key(text(&p["scope"]), text(&p["cwd"]));
    if let Some(id) = p["sessionId"].as_str() {
        let binding = store.find_by_session_id(id).map_err(store_error)?;
        if let Some(row) = &binding {
            return Ok((text(&row["key"]).into(), binding));
        }
        if !deleting {
            return Err(internal("ORCHESTRATOR_TARGET_STALE"));
        }
        return Ok((key, None));
    }
    let binding = store.get(&key).map_err(store_error)?;
    Ok((key, binding))
}

#[cfg(test)]
mod fleet_tests;
