//! Registry-local coordination service. Every decision runs under the journal
//! lock. Credentials and volatile event ordinals live only for this registry.
mod control;
mod event;
mod handoff;
pub(crate) mod lifecycle;
mod ownership;
mod params;
mod registration;
#[cfg(test)]
mod tests;

use crate::{
    jsjson::{self, Document},
    methods::RequestParams,
    paths::AppPaths,
    projection::{
        agents::Agents,
        context::ReadContext,
        coordination_authority::{controller, sessions},
        shared::{Cache, Shared},
    },
    protocol::{MethodResult, RpcError},
    server::{Method, MethodRegistry},
    store::{
        self,
        coordination_write::{Error, Journal, State, Writer},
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
    // P2-MERGE(p2-startup): omit this registration in read-only shadow mode.
    remove(registry, EVENTS).expect("register agent reads before coordination writes");
    let shared = registry.reads(Arc::new(ReadContext {
        state_dir: paths.app_state_directory.clone(),
    }));
    let service = Arc::new(Service::new(shared));
    for name in [LEASE, SUBMIT, HANDOFF, EVENTS] {
        let service = service.clone();
        registry.register(name, move |_, raw: Box<RawValue>| {
            let service = service.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let p = Document(params::parse(name, &raw)?);
                    service.request(name, &p).map(Document)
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
    writer: Writer,
    local: Mutex<Local>,
    hooks: Box<dyn Hooks>,
    pages: Mutex<(u64, u64, Arc<Agents>)>,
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
    fn records(&self, shared: &Shared) -> Result<Vec<Arc<Value>>, RpcError> {
        sessions(shared).map_err(store_error)
    }
    fn deliver(&self, _handoff: &Value) -> Value {
        json!({"delivery":"pending","deliveryDetail":"This broker has no instruction queue"})
    }
    fn renew_execution(&self, _input: &Value) -> &'static str {
        "not-running"
    }
}
struct Offline;
impl Hooks for Offline {}

#[derive(Default)]
struct Local {
    credentials: HashMap<(String, String), Credential>,
    last_ordinal: u64,
}
struct Credential {
    token: String,
    version: u64,
}

impl Service {
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            pages: Mutex::new((0, 0, Arc::new(Agents::new(shared.clone())))),
            shared,
            writer: Writer::default(),
            local: Mutex::default(),
            hooks: Box::new(Offline),
        }
    }
    fn startup(state_dir: &Path) -> Self {
        Self::new(Shared::new(Arc::new(ReadContext {
            state_dir: state_dir.into(),
        })))
    }

    fn request(&self, name: &str, p: &Value) -> MethodResult {
        if name == EVENTS && p.get("acknowledgeHandoffIds").is_none() {
            return self.page(p);
        }
        let result = self.locked(None, |cx| {
            if matches!(name, LEASE | EVENTS) {
                cx.admit(text(&p["actorSessionId"]))?;
            }
            match name {
                LEASE => control::lease(cx, p),
                SUBMIT => event::submit(cx, p),
                HANDOFF => handoff::transfer(cx, p),
                EVENTS => handoff::acknowledge(cx, p),
                _ => unreachable!(),
            }
        })?;
        match name {
            EVENTS => {
                let mut page = self.page(p)?;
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
                // P2-MERGE(p2-notify): after fsync and token custody, outside the
                // journal lock, enqueue {actorSessionId:recipientSessionId,
                // targetSessionId:recipientSessionId,messageId:handoffId,
                // message:handoffBriefing(record)}. Failure changes only delivery.
                extend(
                    &mut response,
                    &self.hooks.deliver(&record),
                    &["delivery", "deliveryDetail"],
                );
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
        let mut pages = self.pages.lock();
        let generation = self.shared.generation(Cache::Replay);
        let catalog = self.shared.generation(Cache::Catalog);
        if (generation, catalog) != (pages.0, pages.1) {
            *pages = (
                generation,
                catalog,
                Arc::new(Agents::new(self.shared.clone())),
            );
        }
        let view = pages.2.clone();
        drop(pages);
        view.events(p)
    }

    fn run(
        &self,
        records: Vec<Arc<Value>>,
        operation: impl FnOnce(&mut Context<'_>) -> MethodResult,
    ) -> MethodResult {
        self.locked(Some(records), operation)
    }

    fn locked(
        &self,
        supplied: Option<Vec<Arc<Value>>>,
        operation: impl FnOnce(&mut Context<'_>) -> MethodResult,
    ) -> MethodResult {
        let mut local = self.local.lock();
        // P2-MERGE(p2-orch): hold canonical binding authority across lookup,
        // Strigoi admission and the complete mutation before releasing the permit.
        self.writer
            .locked(&self.shared.ctx.state_dir, &self.shared, |journal| {
                // Take the session snapshot after waiting for both locks. An exit
                // observed while this request queued must fence acquisition.
                let records = match supplied {
                    Some(records) => records,
                    None => match self.hooks.records(&self.shared) {
                        Ok(records) => records,
                        Err(err) => return Ok(Err(err)),
                    },
                };
                Ok(operation(&mut Context {
                    journal,
                    records: records
                        .into_iter()
                        .map(|r| (text(&r["id"]).to_owned(), r))
                        .collect(),
                    hooks: self.hooks.as_ref(),
                    shared: &self.shared,
                    local: &mut local,
                }))
            })
            .map_err(journal_error)?
    }
}

trait Storage {
    fn state(&self) -> &State;
    fn append(&mut self, row: Value) -> Result<(), Error>;
}
impl Storage for Journal<'_> {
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
        // P2-MERGE(p2-orch): use this same post-fsync, process-local custodian for
        // launches, controller calls, resident recovery and reporting. No restore on startup.
        for outcome in array(&result["outcomes"]) {
            self.cache(
                text(&actor["controllerId"]),
                text(&outcome["subjectId"]),
                outcome,
            );
        }
    }

    fn receipt(&self, mutation: &str, operation: &str) -> Result<Option<Document>, RpcError> {
        let Some(r) = self.state().receipts.get(mutation) else {
            return Ok(None);
        };
        let r = jsjson::document(r).map_err(internal)?;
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
        self.commit(changes)
    }

    fn commit(&mut self, mut row: Value) -> Result<(), RpcError> {
        row["schemaVersion"] = json!(1);
        row["recordType"] = json!("worker-coordination.transaction");
        row["transactionId"] = json!(self.id());
        row["persistedAt"] = json!(self.now());
        // Journal normalizes field order through the same schema as replay.
        self.journal.append(row).map_err(journal_error)?;
        // P2-MERGE(p2-startup): after fsync, project the committed transaction's
        // audits, events and handoffs in that order via activityCoordinationStore,
        // using post-commit subject -> resources.sessionId mappings. Note gaps
        // on capture failure without rejecting the durable transaction.
        Ok(())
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

fn zod_len(s: &str) -> usize {
    char::decode_utf16(jsjson::utf16_units(s)).count()
}
fn hash_json(v: &Value) -> Result<String, RpcError> {
    let bytes = jsjson::stringify(v).map_err(internal)?;
    Ok(hex::encode(Sha256::digest(bytes.as_bytes())))
}
