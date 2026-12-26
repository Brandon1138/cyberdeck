//! Write-side feed. One service per writable registry.
mod admission;
mod attention;
mod capture;
mod delivery;
pub use delivery::Render;
mod flush;
pub use flush::{Preparation, Prepared};
mod inbox;
mod instructions;
mod legacy;
mod lifecycle;
pub(in crate::methods) mod matters;
mod native;
mod observation;
mod producer;
mod results;
mod routing;
mod schedule;
mod settlement;
mod succession;
mod terminal;
#[cfg(test)]
mod tests;
mod timers;
mod wait;

use super::agents::params;
use crate::{
    jsjson::{self, Document},
    projection::{
        agents::AgentsView as Agents,
        context::ReadContext,
        shared::{Cache, Shared},
    },
    protocol::{MethodResult, RpcError},
    server::MethodRegistry,
    store::{
        self, InstructionStore, OrchestratorNotificationStore as Inbox, attention as records,
        notices,
        notifications::{Dedupe, Stamps},
    },
};
use parking_lot::Mutex;
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, OnceLock},
};

type Result<T> = std::result::Result<T, RpcError>;
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn num(v: &Value) -> u64 {
    jsjson::js_number_to_index(v).unwrap_or_default()
}
fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn select(v: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&k| {
                v.get(k)
                    .map(|child| (k.to_owned(), jsjson::clone_value(child)))
            })
            .collect(),
    )
}
fn remove(v: &mut Value, keys: &[&str]) {
    if let Some(obj) = v.as_object_mut() {
        for key in keys {
            obj.shift_remove(*key);
        }
    }
}
fn extend(out: &mut Value, v: &Value, keys: &[&str]) {
    for &k in keys {
        if let Some(value) = v.get(k) {
            out[k] = jsjson::clone_value(value);
        }
    }
}
fn internal(e: impl ToString) -> RpcError {
    RpcError::new("INTERNAL_ERROR", e.to_string())
}
fn store_error(e: store::StoreError) -> RpcError {
    match e {
        store::StoreError::Io(_) | store::StoreError::Sqlite(_) => internal(e),
        _ => RpcError::new(e.code(), e.to_string()),
    }
}
fn digest(v: &Value) -> Result<String> {
    Ok(hex::encode(Sha256::digest(
        jsjson::stringify(v).map_err(internal)?,
    )))
}
fn millis(v: &Value) -> i64 {
    jsjson::date_parse_ms(text(v)).unwrap_or_default()
}
fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}
fn prefix(s: &str, n: usize) -> String {
    jsjson::utf16_slice(s, 0, Some(n as isize))
}

struct System;
impl Stamps for System {
    fn now(&self) -> String {
        Agents::feed_time(now_ms())
    }
    fn id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

/// Phase 3 supplies live observations and wakes. No invocation starts a
/// provider or treats an absent runtime as a successful submission.
pub trait Runtime: Send + Sync {
    fn worker_truth(&self, _id: &str) -> Option<Value> {
        None
    }
    fn turns_before_input(&self, _id: &str) -> u64 {
        0
    }
    fn token_count(&self, _id: &str) -> Option<u64> {
        None
    }
    fn live_result(&self, _id: &str) -> Option<String> {
        None
    }
    fn wait_snapshot(&self, _id: &str, _turn: u64, _limit: usize) -> Option<Value> {
        None
    }
    fn changed(&self, _controller: &str) {}
    /// Called only after the durable attempt fence. Return the engine's delivery
    /// result or a coded refusal. None uses the recovered catalog boundary.
    fn recovered_only(&self) -> bool {
        false
    }
    fn recovered_session(&self, _id: &str) -> bool {
        self.recovered_only()
    }
    /// Captures the live generation now and returns a one-shot render
    /// operation after reconciliation outside the binding and writer gates.
    fn prepare_delivery(&self, _id: &str) -> Option<Preparation> {
        None
    }
    fn submit(&self, _record: &Value, _source: &str) -> Option<MethodResult> {
        None
    }
    fn verify(&self, _session: &str, _instruction: &str) {}
    fn recovery_pending(&self, _session: &str) -> bool {
        false
    }
    fn stopping(&self, _session: &str) -> bool {
        false
    }
    fn deadline(&self, _controller: &str, _at_ms: Option<i64>) {}
}
impl Runtime for System {
    fn recovered_only(&self) -> bool {
        true
    }
}

struct Sources {
    model: Arc<Agents>,
    generations: [u64; 3],
}
impl Sources {
    fn generations(shared: &Shared) -> [u64; 3] {
        [Cache::Config, Cache::Catalog, Cache::Replay].map(|cache| shared.generation(cache))
    }
}

pub struct Feed {
    pub(super) custody: Arc<Mutex<super::leases::Local>>,
    pub(super) control: OnceLock<std::sync::Weak<super::control::ControlMethods>>,
    pub(super) resident: OnceLock<std::sync::Weak<super::strigoi::Control>>,
    pub(super) admission: Arc<super::strigoi::admission::Admission>,
    shared: Arc<Shared>,
    sources: Mutex<Arc<Sources>>,
    clock: Arc<dyn Stamps>,
    runtime: Arc<dyn Runtime>,
    delivered: Mutex<HashMap<String, std::collections::BTreeSet<u64>>>,
    updates: tokio::sync::broadcast::Sender<Arc<str>>,
    tickets: Mutex<HashMap<String, wait::Ticket>>,
    producer: Mutex<settlement::State>,
    announced: Mutex<producer::Announced>,
    active: Mutex<indexmap::IndexMap<String, HashSet<String>>>,
    evidence: Arc<store::strigoi::StrigoiStore>,
    instructions: Mutex<InstructionStore>,
    flushes: Mutex<flush::Flights>,
    native_cursor: Mutex<Option<crate::runtime::observe::NativeActivityCursor>>,
    inbox: Mutex<Option<Inbox>>,
    #[cfg(test)]
    replay_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    timers: Mutex<timers::Timers>,
    windows: Mutex<HashMap<String, legacy::Window>>,
}
impl Feed {
    pub fn open(root: &Path) -> Self {
        Self::with_ports(root, Arc::new(System), Arc::new(System))
    }
    pub fn with_ports(root: &Path, clock: Arc<dyn Stamps>, runtime: Arc<dyn Runtime>) -> Self {
        let shared = Shared::new(Arc::new(ReadContext {
            state_dir: root.to_owned(),
        }));
        Self::new(
            shared.clone(),
            Arc::new(Agents::new(shared)),
            clock,
            runtime,
        )
    }
    pub(super) fn new(
        shared: Arc<Shared>,
        model: Arc<Agents>,
        clock: Arc<dyn Stamps>,
        runtime: Arc<dyn Runtime>,
    ) -> Self {
        let sources = Sources {
            model,
            generations: Sources::generations(&shared),
        };
        Self {
            admission: Arc::default(),
            flushes: Default::default(),
            native_cursor: Default::default(),
            custody: Default::default(),
            control: Default::default(),
            resident: Default::default(),
            evidence: store::strigoi::StrigoiStore::for_writes(&shared),
            instructions: Mutex::new(InstructionStore::new(&shared.ctx.state_dir)),
            announced: Mutex::default(),
            active: Mutex::default(),
            inbox: Mutex::default(),
            #[cfg(test)]
            replay_hook: Mutex::default(),
            shared,
            sources: Mutex::new(Arc::new(sources)),
            clock,
            runtime,
            delivered: Mutex::default(),
            updates: tokio::sync::broadcast::channel(256).0,
            tickets: Mutex::default(),
            producer: Mutex::default(),
            timers: Mutex::default(),
            windows: Mutex::default(),
        }
    }
    fn sources(&self) -> Arc<Sources> {
        let mut sources = self.sources.lock();
        let generations = Sources::generations(&self.shared);
        if sources.generations != generations {
            *sources = Arc::new(Sources {
                model: Arc::new(Agents::new(self.shared.clone())),
                generations,
            });
        }
        sources.clone()
    }
    fn root(&self) -> &Path {
        &self.shared.ctx.state_dir
    }
    fn now(&self) -> String {
        self.clock.now()
    }
    fn clock(&self) -> &dyn Stamps {
        self.clock.as_ref()
    }
    fn ledger(&self, id: &str) -> Result<Document> {
        self.shared
            .transcript
            .lock()
            .read_completion_ledger(id)
            .map(Document)
            .map_err(store_error)
    }
    fn serialized<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let gate = records::authority(self.root()).map_err(store_error)?;
        let _guard = gate.lock();
        work()
    }
    fn execute(&self, method: &str, p: &Value) -> MethodResult {
        let _permit = self.admit(method, p)?;
        self.serialized(|| match method {
            "fleet.instruction.withdraw" => self.withdraw(p),
            "agent.attention.arm" => self.arm(p),
            "agent.attention.cancel" => self.cancel(p),
            "agent.instruction.list" => self
                .instruction_list(p["targetSessionId"].as_str())
                .map(Value::Array),
            "agent.notifications.read"
            | "agent.notifications.peek"
            | "agent.notifications.configure"
            | "agent.notifications.notice" => self.notifications(method, p),
            _ => Err(RpcError::new(
                "METHOD_NOT_FOUND",
                format!("Unknown method {method}"),
            )),
        })
    }

    fn notifications(&self, method: &str, p: &Value) -> MethodResult {
        let sources = self.sources();
        let model = &sources.model;
        let actor = text(&p["actorSessionId"]);
        let peek = method == "agent.notifications.peek";
        let notice = method == "agent.notifications.notice";
        let Some(binding) = model.feed_binding(actor, !peek)? else {
            if peek || notice {
                return Ok(json!({}));
            }
            return Err(RpcError::new(
                "ACTOR_NOT_AUTHORIZED",
                format!("{actor} is not a bound Cyberdeck orchestrator"),
            ));
        };
        let cid = Agents::feed_controller(&binding);
        let mut inbox = self.inbox()?;
        if peek || notice {
            return self.show(&mut inbox, &cid, peek);
        }
        if method == "agent.notifications.configure" {
            let before = inbox.boundary.lines;
            let policy = inbox
                .configure(self.clock(), &cid, &p["policy"])
                .map_err(store_error)?;
            if before != inbox.boundary.lines {
                self.changed(&inbox, &cid)
            }
            return Ok(json!({"policy":policy}));
        }
        let epoch = p["attentionEpoch"].as_str();
        let ack = if let Some(receipt) = p["attentionReceiptId"].as_str() {
            let ids = self.acknowledge(actor, epoch.unwrap_or_default(), receipt)?;
            inbox
                .ack(self.clock(), &cid, 0, Some(&ids))
                .map_err(store_error)?
        } else if let Some(through) = p["acknowledgeThrough"].as_u64() {
            inbox
                .ack(self.clock(), &cid, through, None)
                .map_err(store_error)?
        } else {
            false
        };
        if ack {
            self.changed(&inbox, &cid)
        }
        let filter = |k: &str| {
            p[k].as_array()
                .map(|items| items.iter().map(text).collect::<Vec<_>>())
        };
        let cursor = num(&p["cursor"]);
        let page = inbox.list_pending(
            &cid,
            cursor,
            num(&p["limit"]) as usize,
            filter("kinds").as_deref(),
            filter("severities").as_deref(),
        );
        let next = page.last().map_or(cursor, |r| num(&r["cursor"]));
        let limit = num(&p["maxResultChars"]) as usize;
        let mut items = Vec::new();
        for mut row in page {
            let id = text(&row["sessionId"]);
            match model.feed_session(id) {
                Ok(target)
                    if !Agents::feed_allows(&binding, "thread.read", None, &target["cwd"]) =>
                {
                    continue;
                }
                Err(e) if e.code != "SESSION_NOT_FOUND" => return Err(e),
                _ => {}
            }
            if row["kind"] == "settled"
                && let Some(turn) = row["completionTarget"].as_u64()
                && let Ok(mut result) = self.result(model, id, turn, limit)
                && result["status"] == "completed"
            {
                self.deliver(&mut result, turn, "notification");
                row["result"] = result;
            }
            items.push(row);
        }
        let attention = if let Some(epoch) = epoch {
            let ids = items.iter().map(|row| row["id"].clone()).collect();
            Some(self.read_page(actor, epoch, ids, limit)?)
        } else {
            None
        };
        let mut out = json!({"notifications":items,"nextCursor":next,"pending":inbox.pending_count(&cid),
            "dropped":inbox.dropped(&cid)["sinceAcknowledged"],"policy":inbox.policy(&cid)});
        if let Some(page) = attention {
            out["attention"] = page;
        }
        Ok(out)
    }

    fn snapshot(&self, inbox: &Inbox, cid: &str) -> Option<(Value, Vec<Value>)> {
        let page = inbox.list_pending(cid, 0, 50, None, None);
        let dropped = num(&inbox.dropped(cid)["sinceAcknowledged"]);
        if page.is_empty() && dropped == 0 {
            return None;
        }
        let notice = Agents::feed_notice(
            &page,
            inbox.pending_count(cid),
            dropped,
            millis(&json!(self.now())),
        );
        Some((notice, page.into_iter().map(|r| r["id"].clone()).collect()))
    }
    fn show(&self, inbox: &mut Inbox, cid: &str, peek: bool) -> MethodResult {
        if peek {
            let head = inbox.head_cursor(cid);
            return Ok(self
                .snapshot(inbox, cid)
                .map_or_else(|| json!({}), |(n, _)| json!({"notice":n,"cursor":head})));
        }
        let Some(owner) = self.sources().model.feed_owner(cid)? else {
            return Ok(json!({}));
        };
        let actor = text(&owner["sessionId"]);
        self.recover_wake(inbox, cid, actor)?;
        let head = inbox.head_cursor(cid);
        let Some((notice, ids)) = self.snapshot(inbox, cid) else {
            return Ok(json!({}));
        };
        let state = inbox.notice_state(cid);
        let seen = num(&state["lastNoticedCursor"])
            .max(notices::shown(self.root(), actor).unwrap_or_default());
        let elapsed = state.get("lastNoticedAt").is_some_and(|at| {
            millis(&json!(self.now())) - millis(at)
                >= num(&inbox.policy(cid)["quietMinutes"]) as i64 * 60_000
        });
        if head <= seen && !elapsed {
            return Ok(json!({}));
        }
        inbox.notice(self.clock(), cid, head).map_err(store_error)?;
        inbox
            .deliver(self.clock(), cid, &ids, "tool-result")
            .map_err(store_error)?;
        self.rewrite(inbox, cid)?;
        self.inbox_changed(inbox, cid);
        Ok(json!({"notice":notice}))
    }
    fn changed(&self, inbox: &Inbox, cid: &str) {
        // Hook projection is best-effort on background announcements.
        let _ = self.rewrite(inbox, cid);
        if inbox.pending_count(cid) == 0
            && let Ok(Some(owner)) = self.sources().model.feed_owner(cid)
        {
            let _ = self.withdraw_legacy(cid, text(&owner["sessionId"]));
        }
        self.inbox_changed(inbox, cid);
    }
    fn rewrite(&self, inbox: &Inbox, cid: &str) -> Result<()> {
        let Some(owner) = self.sources().model.feed_owner(cid)? else {
            return Ok(());
        };
        let actor = text(&owner["sessionId"]);
        let file = self.snapshot(inbox, cid).map(|(n, _)| {
            json!({
                "schemaVersion":1,"controllerId":cid,"sessionId":actor,"cursor":inbox.head_cursor(cid),
                "noticedCursor":inbox.notice_state(cid)["lastNoticedCursor"],"pending":n["pending"],
                "dropped":n["dropped"],"text":n["text"],"writtenAt":self.now(),"quietMinutes":inbox.policy(cid)["quietMinutes"]
            })
        });
        notices::rewrite(self.root(), actor, file.as_ref()).map_err(store_error)
    }

    pub async fn dispatch(self: Arc<Self>, name: &str, params: Box<RawValue>) -> MethodResult {
        let method = name.to_owned();
        if name == "agent.worker.wait" {
            let p = tokio::task::spawn_blocking(move || params::parse_writable(&method, &params))
                .await
                .map_err(internal)??;
            return self.wait(p).await;
        }
        crate::server::writers::spawn(move || {
            let p = params::parse_writable(&method, &params)?;
            self.execute(&method, &p).map(Document)
        })
        .await
        .map_err(internal)?
        .map(Document::into_value)
    }
}

pub(crate) use lifecycle::register;
