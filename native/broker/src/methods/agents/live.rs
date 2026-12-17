//! Writable RPCs share the existing registry, feed, binding authority and coordination writer.
//! Synchronous store entry points run on tracked blocking workers, including activation hooks.
use super::{catalog::Catalog, params, policy::Preferences};
use crate::projection::context::ReadContext;
pub(crate) use crate::{
    jsjson,
    methods::{leases::workers, notify::Feed, orchestrators, sessions::core::SessionCore},
    projection::{agents::Agents, shared::Shared},
    protocol::{MethodResult, RpcError},
    runtime::contract::{
        LaunchHooks, RegistryError, SessionLifecyclePort, SessionLookupPort, Task,
    },
    server::{MethodRegistry, writers},
    store::{self, OrchestratorStore},
};
pub(crate) use parking_lot::Mutex;
use serde_json::value::RawValue;
pub(crate) use serde_json::{Value, json};
pub(crate) use std::sync::Arc;

pub(super) const METHODS: &[&str] = &[
    "agent.worker.start",
    "agent.worker.startMany",
    "agent.worker.control",
    "worker.capabilities",
    "worker.checkpoint.request",
    "scout.egress",
    "orchestrator.ensure",
    "orchestrator.create",
    "orchestrator.get",
    "orchestrator.capabilities",
    "agent.orchestrator.stop",
    "agent.orchestrator.forceStop",
    "agent.orchestrator.answerModal",
    "agent.orchestrator.inspect",
    "agent.thread.enqueue",
    "agent.scout.read",
];
type Cursors = std::collections::HashMap<(String, String, String), u64>;
pub struct Live {
    scout_cursors: tokio::sync::Mutex<Cursors>,
    pub(crate) core: Arc<SessionCore>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) feed: Arc<Feed>,
    pub(crate) worker: Catalog,
    pub(crate) orc: Catalog,
    pub(super) preferences: Mutex<Preferences>,
    pub(crate) bind: tokio::sync::Mutex<()>,
    pub(crate) pages: Agents,
}

pub(crate) fn register(registry: &mut MethodRegistry, ctx: Arc<ReadContext>) {
    let shared = registry.reads(ctx);
    let live = Arc::new(Live {
        core: registry.sessions().expect("writable session owner"),
        feed: registry.feed.clone().expect("writable feed"),
        worker: Catalog::default(),
        orc: Catalog::default(),
        preferences: Default::default(),
        scout_cursors: Default::default(),
        bind: Default::default(),
        pages: Agents::new(shared.clone()),
        shared,
    });
    install(registry, live)
}

pub(crate) fn install(registry: &mut MethodRegistry, live: Arc<Live>) {
    live.core
        .install_modal(Arc::new(super::descriptor::describe));
    orchestrators::manager::register_peer(registry, live.clone());
    for &method in METHODS {
        let live = live.clone();
        let handler = move |_, raw: Box<RawValue>| {
            let live = live.clone();
            async move {
                writers::spawn(move || {
                    let p = params::parse_writable(method, &raw)?;
                    live.call(method, p).map(jsjson::Document)
                })
                .await
                .map_err(internal)?
                .map(jsjson::Document::into_value)
            }
        };
        if matches!(method, "agent.orchestrator.inspect" | "agent.scout.read") {
            registry.wrap_read(method, |_| Box::new(handler))
        } else {
            registry.register(method, handler)
        }
    }
}

impl Live {
    fn call(self: &Arc<Self>, name: &str, p: Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        match name {
            "agent.worker.start" => self.start_worker(p).map_err(|e| e.0),
            "agent.worker.startMany" => self.start_many(p),
            "worker.capabilities" | "orchestrator.capabilities" => {
                let orc = name == "orchestrator.capabilities";
                let catalog = if orc { &self.orc } else { &self.worker };
                Ok(Value::Array(
                    catalog
                        .all(orc)
                        .iter()
                        .filter(|e| p.get("provider").is_none() || p["provider"] == e["provider"])
                        .cloned()
                        .collect(),
                ))
            }
            "agent.scout.read" => self.scout(&p),
            "agent.thread.enqueue" => self.feed.enqueue_instruction(&p),
            "scout.egress" => self.egress(&p),
            "orchestrator.ensure" | "orchestrator.get" | "orchestrator.create" => {
                self.manage(name, &p)
            }
            "agent.orchestrator.inspect" => self.inspect(&p),
            _ => self.feed.admitted(actor, || match name {
                "agent.orchestrator.answerModal" => self.answer_orchestrator(&p),
                "agent.orchestrator.stop" | "agent.orchestrator.forceStop" => {
                    self.stop_orchestrator(&p, name.ends_with("forceStop"))
                }
                "agent.worker.control" => self.control(&p),
                "worker.checkpoint.request" => self.checkpoint(&p, None),
                _ => unreachable!(),
            }),
        }
    }

    fn scout(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let id = text(&p["sessionId"]);
        let b = self.require(actor, false)?;
        let r = self.core.get(id).map_err(rpc)?;
        if !allows(&b, "thread.read", &r["cwd"]) {
            return Err(RpcError::new(
                "CAPABILITY_DENIED",
                "thread.read is outside this orchestrator's grant",
            ));
        }
        let artifact = text(&p["artifact"]);
        let after = p["afterByte"].as_u64().unwrap_or_default();
        let limit = p["maxBytes"].as_u64().unwrap_or(4096);
        let key = (actor.to_owned(), id.to_owned(), artifact.to_owned());
        let mut cursors = self.scout_cursors.blocking_lock();
        let previous = cursors.get(&key).copied().unwrap_or_default();
        if after < previous {
            return Err(RpcError::new(
                "STALE_SCOUT_ARTIFACT_CURSOR",
                format!(
                    "Scout {id} {artifact} artifact was already read through byte {previous}; continue from that byte cursor"
                ),
            ));
        }
        let mut result = block(
            self.core
                .read_scout_artifact(id, artifact, after, limit as usize),
        )
        .map_err(rpc)?;
        cursors.insert(
            key,
            previous.max(result["nextByte"].as_u64().unwrap_or_default()),
        );
        result["handle"] = format!("scout://{id}/{artifact}").into();
        result["stable"] = (!r["exitCode"].is_null()).into();
        copy(&mut result, &r["scout"], &["terminalState"]);
        Ok(result)
    }

    pub(crate) fn get(&self, id: &str) -> Option<Value> {
        self.core.get(id).ok()
    }
    pub(crate) fn binding(&self, id: &str) -> Result<Option<Value>, RpcError> {
        self.shared
            .bindings
            .lock()
            .find_by_session_id(id)
            .map_err(internal)
    }
    pub(crate) fn require(&self, id: &str, active: bool) -> MethodResult {
        let Some(binding) = self.binding(id)? else {
            let d = self.pages.describe(&json!({"actorSessionId":id}))?;
            let code = if d["status"] == "orphaned" {
                "ACTOR_BINDING_ORPHANED"
            } else {
                "ACTOR_NOT_AUTHORIZED"
            };
            return Err(RpcError::new(
                code,
                format!(
                    "{id} is not a bound Cyberdeck orchestrator ({}). {}",
                    text(&d["status"]),
                    text(&d["remedy"])
                ),
            ));
        };
        if active && !self.get(id).as_ref().is_some_and(active_orc) {
            return Err(RpcError::new(
                "ACTOR_NOT_ACTIVE",
                format!("{id} is not an active Cyberdeck orchestrator"),
            ));
        }
        Ok(binding)
    }
    pub(crate) fn audit(&self, kind: &str, id: &str, data: Value) -> Result<(), RpcError> {
        store::Journal::new(&self.shared.ctx.state_dir)
            .append(&json!({"id":uuid(),"type":kind,"sessionId":id,"occurredAt":now(),"data":data}))
            .map_err(internal)
    }
}

pub(crate) fn active_orc(r: &Value) -> bool {
    r["kind"] == "orchestrator"
        && r["executionState"] == "active"
        && r.get("exitCode").is_some_and(Value::is_null)
}
pub(crate) fn allows(b: &Value, cap: &str, cwd: &Value) -> bool {
    let g = &b["grant"];
    array(&g["capabilities"]).iter().any(|c| c == cap)
        && (g["scope"]["kind"] == "fleet"
            || g["scope"]["kind"] == "workspace" && g["scope"]["cwd"] == *cwd)
}
pub(crate) fn block<F: Future>(task: F) -> F::Output {
    tokio::runtime::Handle::current().block_on(task)
}
pub(crate) fn internal(e: impl ToString) -> RpcError {
    RpcError::new("INTERNAL_ERROR", e.to_string())
}
pub(crate) fn rpc(e: RegistryError) -> RpcError {
    RpcError::new(e.code, e.message)
}
pub(crate) fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub(crate) fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .expect("UTC")
}
pub(crate) fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
pub(crate) fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
pub(crate) fn copy(out: &mut Value, v: &Value, keys: &[&str]) {
    for &key in keys {
        if let Some(value) = v.get(key) {
            out[key] = value.clone()
        }
    }
}
pub(crate) fn merge(out: &mut Value, v: Value) {
    if let Value::Object(map) = v {
        out.as_object_mut().expect("result").extend(map);
    }
}
