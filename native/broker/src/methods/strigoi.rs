//! Durable Strigoi control. The provider wake is asynchronous in TypeScript:
//! callers see the committed intent, not the result of a later launch.
pub(super) mod admission;
mod continuation;
mod continuity;
mod deadlines;
mod foreground;
mod launch;
mod legacy;
mod lifecycle;
mod maintenance;
mod recovery;
mod runtime;
mod succession;
mod turns;
pub use legacy::probe as probe_legacy_retirement;
use lifecycle::{num, terminal};
pub use runtime::{Activation, Boundary, LaunchOutcome, LaunchReservation, SessionStarter};
mod params;

use super::RequestParams;
use crate::{
    jsjson,
    projection::{
        agents::Agents,
        context::ReadContext,
        shared::{Cache, Shared},
    },
    protocol::{MethodResult, RpcError},
    server::MethodRegistry,
    store::{
        StoreError,
        strigoi::{Environment, StrigoiStore, System},
    },
};
use admission::Admission;
use serde_json::{Value, json, value::RawValue};
use std::{collections::HashSet, path::Path, sync::Arc};
type Result<T> = std::result::Result<T, RpcError>;
const METHODS: [&str; 12] = [
    "strigoi.configure",
    "strigoi.submit",
    "strigoi.inspect",
    "strigoi.legacyRetirementConfirm",
    "strigoi.disable",
    "strigoi.suspend",
    "strigoi.resume",
    "strigoi.renew",
    "agent.strigoi.acknowledge",
    "agent.strigoi.checkpoint",
    "agent.strigoi.renew",
    "strigoi.legacyRetirementInspect",
];

/// Retained-only callers cannot infer process ownership from a durable PID.
pub trait Runtime: Send + Sync {
    fn sessions(&self) -> Option<&dyn SessionStarter> {
        None
    }
    fn environment(&self) -> Arc<dyn Environment> {
        Arc::new(System)
    }
    fn alfred_skill_path(&self) -> std::path::PathBuf {
        std::env::home_dir()
            .unwrap_or_default()
            .join(".local/share/strigoi/skills/alfred/SKILL.md")
    }
    fn validate_selection(&self, p: &Value) -> Result<()> {
        if matches!(text(&p["model"]), "gpt-5.6-sol" | "gpt-5.6-terra") {
            return Ok(());
        }
        Err(RpcError::new(
            "ORCHESTRATOR_SELECTION_UNSUPPORTED",
            format!(
                "Unsupported orchestrator selection: codex:{}",
                text(&p["model"])
            ),
        ))
    }
    fn owns(&self, _session: &str) -> bool {
        false
    }
    fn maintenance_held(&self) -> bool {
        false
    }
    fn stop_detached(&self, _state: &Value) -> Result<()> {
        Ok(())
    }
    fn wake_succession(&self) {}
    fn stop_owned(&self, state: &Value) -> Result<()> {
        if self.maintenance_held() {
            return self.stop_detached(state);
        }
        if let Some(reg) = self.sessions() {
            for who in [&identity(state), &state["transition"]["successor"]] {
                if let Some(id) = who["sessionId"].as_str()
                    && self.owns(id)
                    && reg
                        .get(id)?
                        .is_some_and(|r| r["generation"] == who["generation"])
                {
                    reg.stop(who)?;
                }
            }
        }
        Ok(())
    }
    fn legacy_probe(&self, _state: &Value, _record: &Value) -> MethodResult {
        Err(code("STRIGOI_LEGACY_PROBE_UNAVAILABLE"))
    }
}
pub struct Offline;
impl Runtime for Offline {}

pub struct Control {
    shared: Arc<Shared>,
    store: StrigoiStore,
    env: Arc<dyn Environment>,
    runtime: Arc<dyn Runtime>,
    admission: Arc<Admission>,
    lifecycle: lifecycle::Lifecycle,
    deadlines: deadlines::Deadlines,
    instructions: std::sync::OnceLock<parking_lot::Mutex<crate::store::InstructionStore>>,
}
pub fn register(registry: &mut MethodRegistry, ctx: Arc<ReadContext>) {
    register_with(registry, ctx, Arc::new(runtime::Broker));
}
pub fn register_with(
    registry: &mut MethodRegistry,
    ctx: Arc<ReadContext>,
    runtime: Arc<dyn Runtime>,
) -> std::sync::Weak<Control> {
    // The writable registry installs the feed first. Both services must
    // see exactly the same active permits and frozen resident generations.
    let admission = registry
        .feed
        .as_ref()
        .map(|feed| feed.admission.clone())
        .unwrap_or_default();
    let service = Arc::new(Control::from_shared(
        registry.reads(ctx),
        runtime.environment(),
        runtime,
        admission,
    ));
    if let Some(feed) = &registry.feed {
        let _ = feed.resident.set(Arc::downgrade(&service));
    }
    if let Some(core) = registry.sessions() {
        maintenance::register(registry, service.clone(), core);
    }
    for method in METHODS {
        let service = service.clone();
        let handler = move |_: crate::server::Connection, params: Box<RawValue>| {
            let service = service.clone();
            async move {
                crate::server::writers::spawn(move || {
                    let result = service.execute(method, params.as_ref())?;
                    if matches!(
                        method,
                        "strigoi.configure"
                            | "strigoi.submit"
                            | "strigoi.resume"
                            | "strigoi.renew"
                            | "agent.strigoi.renew"
                            | "agent.strigoi.acknowledge"
                    ) {
                        service.wake();
                    }
                    Ok(jsjson::Document(result))
                })
                .await
                .map_err(internal)?
                .map(jsjson::Document::into_value)
            }
        };
        if method == "strigoi.inspect" {
            registry.wrap_read(method, move |_| Box::new(handler));
        } else {
            registry.register(method, handler);
        }
    }
    Arc::downgrade(&service)
}
fn code(name: &str) -> RpcError {
    RpcError::new(name, name)
}
fn internal(message: impl ToString) -> RpcError {
    RpcError::new("INTERNAL_ERROR", message.to_string())
}
fn store_error(e: StoreError) -> RpcError {
    RpcError::new(crate::store::strigoi::rpc_code(&e), e.to_string())
}
fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn blank(s: &str) -> bool {
    s.chars()
        .all(|c| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}
fn remove(v: &mut Value, key: &str) {
    if let Some(map) = v.as_object_mut() {
        map.shift_remove(key);
    }
}
fn append(state: &mut Value, key: &str, row: Value) {
    let mut list = state.get_mut(key).map(Value::take).unwrap_or_default();
    if let Some(items) = list.as_array_mut() {
        items.push(row);
        state[key] = list;
    } else {
        state[key] = Value::Array(vec![row])
    }
}
pub(super) fn identity(state: &Value) -> Value {
    json!({"sessionId":state["activeBinding"]["sessionId"],"incarnation":state["incarnation"],"generation":state["activeGeneration"]})
}
impl Control {
    pub fn new(root: &Path, env: Arc<dyn Environment>, runtime: Arc<dyn Runtime>) -> Self {
        Self::from_shared(
            Shared::new(Arc::new(ReadContext {
                state_dir: root.to_owned(),
            })),
            env,
            runtime,
            Arc::default(),
        )
    }
    fn from_shared(
        shared: Arc<Shared>,
        env: Arc<dyn Environment>,
        runtime: Arc<dyn Runtime>,
        admission: Arc<Admission>,
    ) -> Self {
        let catalog = shared.clone();
        let store = StrigoiStore::with_environment(&shared.ctx.state_dir, env.clone())
            .on_pins_changed(move || catalog.invalidate(Cache::Catalog));
        store.attach_relevance(&shared);
        Self {
            shared,
            store,
            env,
            runtime,
            admission,
            lifecycle: Default::default(),
            deadlines: Default::default(),
            instructions: Default::default(),
        }
    }
    pub fn execute(&self, method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
        if self.runtime.maintenance_held()
            && !matches!(
                method,
                "strigoi.inspect" | "strigoi.suspend" | "strigoi.disable"
            )
        {
            return Err(code("STRIGOI_FROZEN"));
        }
        let p = params::parse(method, raw)?;
        match method {
            "strigoi.inspect" => return self.inspect(),
            "strigoi.legacyRetirementInspect" => return self.legacy(),
            "strigoi.legacyRetirementConfirm" => return self.confirm_legacy(&p),
            "strigoi.submit" => return self.submit(&p),
            _ => {}
        }
        let generated;
        let id = if let Some(id) = p["mutationId"].as_str() {
            id
        } else {
            // Only operator mutations have a Zod default.
            generated = self.env.uuid();
            &generated
        };
        match method {
            "strigoi.configure" => self.configure(p.clone(), id),
            "strigoi.disable" => self.desired("disabled", id),
            "strigoi.suspend" => self.desired("suspended", id),
            "strigoi.resume" => self.desired("enabled", id),
            "strigoi.renew" => {
                let t = self.renew(&p["expectedIncarnation"], text(&p["reason"]), id, None)?;
                self.runtime.wake_succession();
                Ok(t)
            }
            "agent.strigoi.renew" | "agent.strigoi.checkpoint" => {
                let (state, who, controller) = self.actor(text(&p["actorSessionId"]), None)?;
                let permit = self.admission.acquire(&state, &who)?;
                if method == "agent.strigoi.checkpoint" {
                    return self.checkpoint(&who, &controller, &p, id);
                }
                let t = self.renew(&who["incarnation"], text(&p["reason"]), id, Some(&who))?;
                drop(permit);
                self.runtime.wake_succession();
                Ok(t)
            }
            "agent.strigoi.acknowledge" => {
                let (_, who, _) = self.actor(text(&p["actorSessionId"]), None)?;
                self.acknowledge(who, &p, id)?;
                self.runtime.wake_succession();
                Ok(json!({"acknowledged":true}))
            }
            _ => Err(RpcError::new(
                "METHOD_NOT_FOUND",
                format!("Unknown method {method}"),
            )),
        }
    }
    fn agents(&self) -> Agents {
        Agents::new(self.shared.clone())
    }
    fn read(&self) -> MethodResult {
        self.store
            .read()
            .inspect(|s| self.lifecycle.observe(s))
            .map_err(store_error)
    }
    fn actor(&self, actor: &str, expected: Option<&Value>) -> Result<(Value, Value, String)> {
        let state = self.read()?;
        let controller = self
            .agents()
            .resident_generation(&state, Some(actor))?
            .ok_or_else(|| code("STRIGOI_STALE_INCARNATION"))?;
        if state["desired"] != "enabled" {
            return Err(code("STRIGOI_SUSPENDED"));
        }
        let who = identity(&state);
        if expected.is_some_and(|e| *e != who) {
            return Err(code("STRIGOI_STALE_INCARNATION"));
        }
        Ok((state, who, controller))
    }
    fn save(&self, mut next: Value, id: &str) -> MethodResult {
        let revision = next["revision"]
            .as_u64()
            .ok_or_else(|| internal("Invalid Strigoi mutation"))?;
        next["revision"] = (revision + 1).into();
        next["updatedAt"] = self.env.now().into();
        // R2 bindings revalidate the file identity on every resident read.
        // The post-sync hook invalidates the catalog when retention pins change.
        self.store
            .compare_and_swap(revision, id, &next)
            .inspect(|s| self.lifecycle.observe(s))
            .map_err(store_error)
    }
    fn desired(&self, desired: &str, id: &str) -> MethodResult {
        self.set_desired(desired, id, None)
    }
    fn set_desired(&self, desired: &str, id: &str, expected: Option<&str>) -> MethodResult {
        self.lifecycle.fence();
        let validate = |s: &Value| {
            if let Some(target) = expected
                && s["activeBinding"]["sessionId"] != target
                && s["transition"]["successor"]["sessionId"] != target
            {
                return Err(code("STRIGOI_STALE_INCARNATION"));
            }
            Ok(())
        };
        let before = self.read()?;
        validate(&before)?;
        if before.get("activeBinding").is_some() {
            self.admission.freeze(&identity(&before))
        }
        if let Some(successor) = before["transition"].get("successor") {
            self.admission.freeze(successor)
        }
        if desired == "enabled" {
            let state = self.read()?;
            let controller = self.agents().resident_generation(&state, None)?;
            self.store
                .verify_continuity(&state, controller.as_deref())
                .map_err(store_error)?;
        }
        let state = self.store.with_authority(|| {
            let mut state = self.read()?;
            validate(&state)?;
            if desired == "enabled" && state.get("selection").is_none() {
                return Err(code("STRIGOI_NOT_CONFIGURED"));
            }
            if state["desired"] == desired && (desired != "enabled" || state.get("hold").is_none())
            {
                return Ok(state);
            }
            state["desired"] = desired.into();
            if desired != "enabled" {
                continuation::cancel_pending(&mut state);
            }
            if desired == "enabled" {
                remove(&mut state, "hold");
                if state["transition"].get("predecessor").is_none()
                    && state["transition"].get("successor").is_none()
                {
                    remove(&mut state, "transition");
                } else {
                    let t = &mut state["transition"];
                    t["recoveryAttempts"] = 0.into();
                    if t.get("predecessor").is_some()
                        && t["phase"] == "launching"
                        && t.get("successor").is_none()
                    {
                        t["attempts"] = 0.into();
                        remove(t, "nextAttemptAt");
                        remove(t, "launchStartedAt");
                    }
                }
            }
            self.save(state, id)
        })?;
        if desired == "enabled" {
            self.runtime.wake_succession()
        } else {
            self.runtime.stop_owned(&state)?
        }
        self.inspect()
    }
    fn renew(&self, expected: &Value, reason: &str, id: &str, who: Option<&Value>) -> MethodResult {
        if blank(id) || blank(reason) {
            return Err(code("STRIGOI_INVALID_MUTATION"));
        }
        let mutation = format!("renew:{id}");
        self.store.with_authority(|| {
            let mut state = self.read()?;
            if self.runtime.maintenance_held() {
                return Err(code("STRIGOI_FROZEN"));
            }
            if let Some(who) = who {
                self.actor(text(&who["sessionId"]), Some(who))?;
            }
            if let Some(prior) = array(&state["successionRequests"])
                .iter()
                .find(|r| r["mutationId"] == id)
            {
                if prior["expectedIncarnation"] != *expected || prior["reason"] != reason {
                    return Err(code("STRIGOI_MUTATION_CONFLICT"));
                }
                self.store
                    .confirm_mutation(&mutation)
                    .map_err(store_error)?;
                return Ok(state
                    .get("transition")
                    .into_iter()
                    .chain(array(&state["successionHistory"]))
                    .find(|t| t["id"] == prior["transitionId"])
                    .cloned()
                    .unwrap_or_default());
            }
            if state["desired"] != "enabled" {
                return Err(code("STRIGOI_SUSPENDED"));
            }
            if state["incarnation"] != *expected || state.get("activeBinding").is_none() {
                return Err(code("STRIGOI_STALE_INCARNATION"));
            }
            if state.get("transition").is_some()
                && !matches!(text(&state["transition"]["phase"]), "complete" | "aborted")
            {
                return Err(code("STRIGOI_TRANSITION_IN_PROGRESS"));
            }
            // The first reply has the literal's insertion order. A confirmed
            // retry returns Zod's canonical transition order from the journal.
            let transition = json!({
                "id": self.env.uuid(),
                "expectedIncarnation": expected,
                "reason": reason,
                "phase": "requested",
                "attempts": 0,
                "predecessor": identity(&state),
                "requestedAt": self.env.now(),
                "phaseTimes": {"requested": self.env.now()},
                "lastMutationId": mutation,
                "recovery": !self.runtime.owns(text(&state["activeBinding"]["sessionId"]))
            });
            let mut history = array(&state["successionHistory"]).to_vec();
            if let Some(t) = state.get("transition") {
                history.push(t.clone());
            }
            state["successionHistory"] = Value::Array(history);
            state["transition"] = transition.clone();
            remove(&mut state, "hold");
            append(
                &mut state,
                "successionRequests",
                json!({
                    "mutationId": id, "expectedIncarnation": expected,
                    "reason": reason, "transitionId": transition["id"]
                }),
            );
            self.save(state, &mutation)?;
            Ok(transition)
        })
    }
}
#[cfg(test)]
mod tests;
