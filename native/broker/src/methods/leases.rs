//! Registry-local coordination service. Every decision runs under the journal
//! lock. Credentials and volatile event ordinals live only for this registry.
mod batch;
mod control;
mod event;
mod handoff;
pub(crate) mod lifecycle;
mod observers;
mod ownership;
mod params;
mod registration;
#[cfg(test)]
mod tests;
#[path = "workers.rs"]
pub(crate) mod workers;

use crate::{
    jsjson::{self, Document},
    methods::RequestParams,
    paths::AppPaths,
    projection::{
        agents::Agents, context::ReadContext, coordination_authority::controller, shared::Shared,
    },
    protocol::{MethodResult, RpcError},
    server::{Method, MethodRegistry},
    store::{
        self,
        coordination_write::{Error, Journal, State, zod_len},
    },
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use indexmap::IndexMap;
use ownership::*;
use parking_lot::Mutex;
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};
use time::OffsetDateTime;
use uuid::Uuid;

pub use lifecycle::{expire_leases, run_startup_liveness};
pub use registration::run_startup_migration;
pub(crate) use registration::run_startup_migration_on;

const LEASE: &str = "agent.lease.control";
const SUBMIT: &str = "worker.event.submit";
const HANDOFF: &str = "fleet.workerHandoff";
const EVENTS: &str = "agent.worker.events";

pub(crate) fn register(
    registry: &mut MethodRegistry,
    paths: &AppPaths,
    remove: impl FnOnce(&mut MethodRegistry, &str) -> Option<Box<dyn Method>>,
) {
    // Replace the Phase 1 no-ack handler, keeping Agents as the page renderer.
    remove(registry, EVENTS).expect("register agent reads before coordination writes");
    let shared = registry.reads(Arc::new(ReadContext {
        state_dir: paths.app_state_directory.clone(),
    }));
    install(registry, Arc::new(Service::new(shared)));
}

fn install(registry: &mut MethodRegistry, service: Arc<Service>) {
    for name in [LEASE, SUBMIT, HANDOFF, EVENTS] {
        let service = service.clone();
        let clients = registry.fleet_clients.clone();
        registry.register(name, move |_, raw: Box<RawValue>| {
            let service = service.clone();
            let clients = clients.clone();
            async move {
                crate::server::writers::spawn(move || {
                    let p = Document(params::parse(name, &raw)?);
                    let reply = service.request(name, p)?;
                    // Includes successful idempotent replays without journal effects.
                    if name != EVENTS {
                        clients.invalidate();
                    }
                    Ok(Document(reply))
                })
                .await
                .map_err(internal)?
                .map(Document::into_value)
            }
        });
    }
}

struct Service {
    shared: Arc<Shared>,
    queue: batch::Queue,
    local: Arc<Mutex<Local>>,
    hooks: Box<dyn Hooks>,
    pages: Agents,
}

trait Hooks: Send + Sync {
    fn now(&self) -> String {
        iso((OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64)
    }
    fn id(&self) -> String {
        Uuid::new_v4().to_string()
    }
    fn token(&self) -> String {
        URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
    }
    // Phase 3 supplies live registry records. Until then use the same recovered
    // sessions as the read path. Persisted PIDs do not establish liveness.
    fn records(&self, pages: &Agents) -> Result<Vec<Arc<Value>>, RpcError> {
        pages.retained_sessions()
    }
    fn deliver(&self, _handoff: &Value) -> Value {
        json!({"delivery":"pending","deliveryDetail":"This broker has no instruction queue"})
    }
    fn renew_execution(&self, _input: &Value) -> &'static str {
        "not-running"
    }
}

#[derive(Default)]
pub(super) struct Local {
    // Let queued lease mutations batch, but never transfer ownership between
    // a control's credential check and its process or instruction effect.
    control: Arc<tokio::sync::RwLock<()>>,
    pub(crate) watch: std::sync::Weak<workers::watch::Watch>,
    pub(crate) executions: std::sync::Weak<crate::runtime::exec::ExecutionCoordinator>,
    effects: Vec<observers::Effect>,
    credentials: HashMap<(String, String), Credential>,
    last_ordinal: u64,
}
struct Credential {
    token: String,
    version: u64,
}

impl Service {
    fn new(shared: Arc<Shared>) -> Self {
        shared.publication.get_or_init(Default::default);
        Self {
            pages: Agents::new(shared.clone()),
            local: observers::feed(&shared)
                .map(|f| f.custody.clone())
                .unwrap_or_default(),
            hooks: Box::new(workers::ExecutionHooks(Arc::downgrade(&shared))),
            shared,
            queue: Default::default(),
        }
    }
    // Public offline helpers have no registry lease. Match the lifetime
    // ownership order used by broker startup and offline store transitions.
    fn standalone(state_dir: &Path, run: impl FnOnce(Self) -> MethodResult) -> MethodResult {
        let _owner = store::files::try_acquire_file_lock(&state_dir.join("broker.lock.sqlite"))
            .map_err(store_error)?
            .ok_or_else(|| internal("Broker owns this state directory"))?;
        run(Self::startup(state_dir))
    }

    fn startup(state_dir: &Path) -> Self {
        Self::new(Shared::new(Arc::new(ReadContext {
            state_dir: state_dir.into(),
        })))
    }

    fn request(&self, name: &str, p: Document) -> MethodResult {
        if name == EVENTS && p.get("acknowledgeHandoffIds").is_none() {
            return self.page(&p);
        }
        let feed = observers::feed(&self.shared);
        let _permit = if let Some(feed) = &feed
            && matches!(name, LEASE | EVENTS)
        {
            feed.mutation_permit(text(&p["actorSessionId"]))?
        } else {
            None
        };
        let params = Arc::new(p);
        let result = {
            let control =
                matches!(name, LEASE | HANDOFF).then(|| self.local.lock().control.clone());
            let _lease = control.as_ref().map(|gate| gate.blocking_read());
            let reply = self.enqueue(name, params.clone());
            self.resolve(reply)?
        };
        match name {
            EVENTS => {
                let mut page = self.page(&params)?;
                let mut out = json!({});
                extend(
                    &mut out,
                    &page,
                    &[
                        "cursor",
                        "nextCursor",
                        "hasMore",
                        "returned",
                        "view",
                        "state",
                        "stateTruncated",
                    ],
                );
                out["acknowledgedHandoffIds"] = result;
                extend(&mut out, &page, &["handoffsHaveMore", "handoffs"]);
                out["events"] = page["events"].take();
                Ok(out)
            }
            HANDOFF if result["committed"] == true => {
                let mut response = result;
                let record = response
                    .as_object_mut()
                    .and_then(|o| o.shift_remove("handoff"))
                    .expect("committed handoff");
                let delivery = match feed.as_ref() {
                    Some(feed) => {
                        observers::deliver(feed, text(&response["recipientSessionId"]), &record)
                    }
                    None => self.hooks.deliver(&record),
                };
                extend(&mut response, &delivery, &["delivery", "deliveryDetail"]);
                Ok(response)
            }
            LEASE if result["action"] == "renew" && result["idempotentReplay"] != true => {
                let mut response = result;
                let mut renewals = Vec::new();
                for r in array(&response["results"]) {
                    if matches!(text(&r["code"]), "ACQUIRED" | "ALREADY_CONTROLLED")
                        && r.get("leaseVersion").is_some()
                        && r.get("leaseExpiresAt").is_some()
                    {
                        let input = json!({"sessionId":r["workerId"],"leaseVersion":r["leaseVersion"],"leaseExpiresAt":r["leaseExpiresAt"],"controllerId":response["controllerId"]});
                        renewals.push(json!({"workerId":r["workerId"],"status":self.hooks.renew_execution(&input)}));
                    }
                }
                response["executionRenewals"] = json!(renewals);
                Ok(response)
            }
            _ => Ok(result),
        }
    }

    fn page(&self, p: &Value) -> MethodResult {
        // Retry an uncertain barrier before consulting even a cached error.
        if let Some(publication) = self.shared.publication.get() {
            drop(publication.reader(&self.shared).map_err(store_error)?);
        }
        self.pages.events_at(p, || millis(&self.hooks.now()))
    }

    fn run(
        &self,
        records: Vec<Arc<Value>>,
        operation: impl FnOnce(&mut Context<'_>) -> MethodResult,
    ) -> MethodResult {
        let gate = store::attention::authority(&self.shared.ctx.state_dir).map_err(store_error)?;
        let _owner = gate.lock();
        let mut local = self.local.lock();
        let reply = self
            .shared
            .coordination
            .locked(&self.shared.ctx.state_dir, &self.shared, |journal| {
                Ok(operation(&mut self.context(journal, &mut local, records)))
            })
            .map_err(journal_error)?;
        let effects = std::mem::take(&mut local.effects);
        drop(local);
        observers::publish(&self.shared, effects);
        reply
    }

    fn context<'a>(
        &'a self,
        journal: &'a mut Journal<'_>,
        local: &'a mut Local,
        records: Vec<Arc<Value>>,
    ) -> Context<'a> {
        Context {
            journal,
            records: records
                .into_iter()
                .map(|r| (text(&r["id"]).to_owned(), r))
                .collect(),
            hooks: self.hooks.as_ref(),
            shared: &self.shared,
            pages: &self.pages,
            local,
        }
    }
}

trait Storage {
    fn state(&self) -> &State;
    fn receipt_bytes(&self, key: &str) -> store::Result<Option<std::borrow::Cow<'_, str>>>;
    fn append(&mut self, row: Value) -> Result<(), Error>;
}
impl Storage for Journal<'_> {
    fn receipt_bytes(&self, key: &str) -> store::Result<Option<std::borrow::Cow<'_, str>>> {
        self.receipt_bytes(key)
    }
    fn state(&self) -> &State {
        self.state()
    }
    fn append(&mut self, row: Value) -> Result<(), Error> {
        self.append(row)
    }
}

struct Context<'a> {
    journal: &'a mut dyn Storage,
    local: &'a mut Local,
    hooks: &'a dyn Hooks,
    shared: &'a Shared,
    pages: &'a Agents,
    records: IndexMap<String, Arc<Value>>,
}

impl Context<'_> {
    fn state(&self) -> &State {
        self.journal.state()
    }
    fn session(&self, id: &str) -> Option<&Value> {
        self.records.get(id).map(Arc::as_ref)
    }
    fn binding(&self, id: &str) -> Result<Option<Value>, RpcError> {
        // list() tolerates resident corruption, but a targeted lookup must
        // distinguish an absent binding from a conflicting resident session.
        self.shared
            .bindings
            .lock()
            .find_by_session_id(id)
            .map_err(store_error)
    }
    fn parent_controller(&self, record: &Value) -> Result<Option<Value>, RpcError> {
        let Some(id) = record["parentSessionId"].as_str() else {
            return Ok(None);
        };
        Ok(self.binding(id)?.as_ref().map(controller))
    }
    fn now(&self) -> String {
        self.hooks.now()
    }
    fn id(&self) -> String {
        self.hooks.id()
    }
    fn ordinal(&mut self) -> u64 {
        self.local.last_ordinal = self.local.last_ordinal.max(self.state().max_ordinal) + 1;
        self.local.last_ordinal
    }
    fn credential(&self, owner: &str, id: &str) -> Option<&Credential> {
        self.local.credentials.get(&(owner.into(), id.into()))
    }
    fn cache(&mut self, owner: &str, id: &str, outcome: &Value) {
        if let (Some(token), Some(version)) = (
            outcome["leaseToken"].as_str(),
            outcome["leaseVersion"].as_u64(),
        ) {
            self.local.credentials.insert(
                (owner.into(), id.into()),
                Credential {
                    token: token.into(),
                    version,
                },
            );
        }
    }
    fn capture(&mut self, actor: &Value, result: &Value) {
        // Only committed outcomes restore volatile custody, never startup replay.
        for outcome in array(&result["outcomes"]) {
            self.cache(
                text(&actor["controllerId"]),
                text(&outcome["subjectId"]),
                outcome,
            );
        }
    }

    fn replay_ownership(&mut self, receipt: &Value) -> MethodResult {
        let result = replay(receipt)?;
        self.changed(&result);
        Ok(result)
    }

    fn receipt(&self, mutation: &str, operation: &str) -> Result<Option<Document>, RpcError> {
        let Some(r) = self.journal.receipt_bytes(mutation).map_err(store_error)? else {
            return Ok(None);
        };
        let r = jsjson::document(&r).map_err(internal)?;
        if r["operation"] != operation {
            return Err(collision(mutation, text(&r["operation"])));
        }
        Ok(Some(r))
    }

    fn persist(
        &mut self,
        mutation: &str,
        operation: &str,
        result: &Value,
        mut changes: Value,
        hash: Option<&str>,
    ) -> Result<(), RpcError> {
        if zod_len(mutation) > 256 {
            return Err(crate::methods::invalid(&[
                json!({"origin":"string","code":"too_big","maximum":256,"inclusive":true,"path":["receipts",0,"mutationId"],"message":"Too big: expected string to have <=256 characters"}),
            ]));
        }
        let mut receipt =
            json!({"mutationId":mutation,"operation":operation,"recordedAt":self.now()});
        if let Some(h) = hash {
            receipt["requestHash"] = json!(h);
        }
        receipt["result"] = result.clone();
        changes["receipts"] = Value::Array(vec![receipt]);
        self.commit(changes)?;
        if operation != "handoff" {
            self.changed(result);
        }
        Ok(())
    }

    fn commit(&mut self, mut row: Value) -> Result<(), RpcError> {
        row["schemaVersion"] = json!(1);
        row["recordType"] = json!("worker-coordination.transaction");
        row["transactionId"] = json!(self.id());
        row["persistedAt"] = json!(self.now());
        // Journal normalizes field order through the same schema as replay.
        // Journal projects only normalized, durably appended rows.
        self.journal.append(row).map_err(journal_error)
    }
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn num(v: &Value) -> u64 {
    jsjson::js_number_to_index(v).unwrap_or_default()
}
fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn extend(out: &mut Value, v: &Value, keys: &[&str]) {
    for &k in keys {
        if let Some(value) = v.get(k) {
            out[k] = jsjson::clone_value(value);
        }
    }
}
fn digest(s: &str) -> String {
    hex::encode(Sha256::digest(jsjson::node_utf8(s).as_bytes()))
}
fn millis(s: &str) -> i64 {
    jsjson::date_parse_ms(s).unwrap_or_default()
}
fn iso(ms: i64) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|d| d.format(fmt).ok())
        .unwrap_or_default()
}
fn internal(e: impl ToString) -> RpcError {
    RpcError::new("INTERNAL_ERROR", e.to_string())
}
fn store_error(e: store::StoreError) -> RpcError {
    let code = match &e {
        store::StoreError::Io(err) => err
            .raw_os_error()
            .map(|n| format!("{:?}", nix::errno::Errno::from_raw(n)))
            .unwrap_or_else(|| "INTERNAL_ERROR".into()),
        store::StoreError::LockTimeout(_) | store::StoreError::Record { .. } => {
            "INTERNAL_ERROR".into()
        }
        store::StoreError::Sqlite(_) => "ERR_SQLITE_ERROR".into(),
        _ => e.code().into(),
    };
    RpcError::new(code, e.to_string())
}
fn journal_error(e: Error) -> RpcError {
    match e {
        Error::Store(e) => store_error(e),
        Error::Refused(message) => RpcError::new("INVALID_REQUEST", message),
    }
}
fn collision(mutation: &str, prior: &str) -> RpcError {
    RpcError::new(
        "MUTATION_ID_COLLISION",
        format!("mutation {mutation} already used for {prior}"),
    )
}

fn hash_json(v: &Value) -> Result<String, RpcError> {
    let bytes = jsjson::stringify(v).map_err(internal)?;
    Ok(hex::encode(Sha256::digest(bytes.as_bytes())))
}
