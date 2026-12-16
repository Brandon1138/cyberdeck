//! Synchronous control plane. Each broker owns one serialized instance.
//! Snapshot publication precedes journal emission, debit and slot release.
#[path = "jobs_admission.rs"]
mod admission;
pub(crate) use admission::Dispatch;
#[path = "jobs_reconcile.rs"]
mod reconcile;
#[path = "jobs_schema.rs"]
pub(crate) mod schema;

use super::{
    Journal, Result, StoreError, append_synced,
    budgets::{AdmissionScheduler, BudgetLedger},
    complete_jsonl_lines, replay, string, wire,
};
use crate::jsjson;
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Clone)]
pub struct Sources {
    clock: Arc<dyn Fn() -> String + Send + Sync>,
    ids: Arc<dyn Fn() -> String + Send + Sync>,
}
impl Default for Sources {
    fn default() -> Self {
        Self::new(
            || iso((OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64),
            || Uuid::new_v4().to_string(),
        )
    }
}
impl Sources {
    pub fn new(
        clock: impl Fn() -> String + Send + Sync + 'static,
        ids: impl Fn() -> String + Send + Sync + 'static,
    ) -> Self {
        Self {
            clock: Arc::new(clock),
            ids: Arc::new(ids),
        }
    }
    pub fn now(&self) -> String {
        (self.clock)()
    }
    pub fn id(&self) -> String {
        (self.ids)()
    }
    pub fn ms(&self) -> i64 {
        jsjson::date_parse_ms(&self.now()).unwrap_or_default()
    }
}
pub(crate) fn iso(ms: i64) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|d| d.format(fmt).ok())
        .unwrap_or_default()
}
pub(crate) fn error(code: &'static str, message: impl Into<String>) -> StoreError {
    StoreError::diagnostic(code, message, None)
}

fn version(v: &Value, line: Option<usize>) -> Result<()> {
    if let Some(n) = v["schemaVersion"].as_f64().filter(|n| *n != 1.0) {
        let at = line.map(|n| format!(" at line {n}")).unwrap_or_default();
        return Err(StoreError::diagnostic(
            "SCHEMA_VERSION_UNSUPPORTED",
            format!(
                "Unsupported schema version {}{at}",
                ryu_js::Buffer::new().format_finite(n)
            ),
            line,
        ));
    }
    Ok(())
}
pub struct JobStore {
    path: PathBuf,
    sources: Sources,
}
impl JobStore {
    pub fn new(root: &Path, sources: Sources) -> Self {
        Self {
            path: root.join("control-plane/jobs.jsonl"),
            sources,
        }
    }
    pub fn load(&self) -> Result<IndexMap<String, Value>> {
        let mut latest = IndexMap::new();
        let mut seen = HashSet::new();
        complete_jsonl_lines(&self.path, |line, n| {
            let corrupt = |message| StoreError::diagnostic("STORE_CORRUPT", message, Some(n));
            if wire::trim(line).is_empty() {
                return Err(corrupt(format!("Blank record at line {n}")));
            }
            let raw = jsjson::document(line).map_err(|e| {
                corrupt(format!(
                    "Invalid JSON at line {n}: {}",
                    replay::syntax(line, &e)
                ))
            })?;
            version(&raw, Some(n))?;
            let mut row = schema::check(schema::schema("job"), &raw, false).map_err(|issues| {
                corrupt(format!(
                    "Invalid job record at line {n}: {}",
                    schema::pretty(issues)
                ))
            })?;
            jsjson::walk(&row).try_for_each(|v| version(v, Some(n)))?;
            let event = string(&row, "eventId")?;
            if !seen.insert(event.to_owned()) {
                return Err(StoreError::diagnostic(
                    "DUPLICATE_EVENT_ID",
                    format!("Duplicate persistence event {event} at line {n}"),
                    Some(n),
                ));
            }
            latest.insert(
                string(&row["state"]["record"], "id")?.to_owned(),
                row["state"].take(),
            );
            Ok(())
        })?;
        Ok(latest)
    }
    pub fn append(&self, state: &Value) -> Result<()> {
        let parsed = schema::parse_as(&schema::schema("job")["properties"]["state"], state, false)?;
        jsjson::walk(&parsed).try_for_each(|v| version(v, None))?;
        let row = schema::parse(
            "job",
            &json!({"schemaVersion":1,"recordType":"job.snapshot","eventId":self.sources.id(),"persistedAt":self.sources.now(),"state":parsed}),
        )?;
        append_synced(&self.path, &row)
    }
}

/// Phase 3 adapter owns provider dispatch, Git inspection, leases and artifacts.
/// No configured adapter follows TS's DISPATCH_REJECTED settlement path.
pub type Handshake = futures::future::BoxFuture<'static, std::result::Result<(), String>>;

pub trait Adapter: Send + Sync {
    /// Called off the reactor and outside the plane. Synchronous adapters
    /// return immediately after spawning, asynchronous ones return a future.
    fn begin(&self, request: &Value) -> Handshake {
        Box::pin(std::future::ready(self.dispatch(request)))
    }
    fn dispatch(&self, request: &Value) -> std::result::Result<(), String>;
    fn cancel(&self, request: &Value) -> Result<Value>;
}

pub struct JobControlPlane {
    jobs: IndexMap<String, Value>,
    keys: HashMap<String, String>,
    store: JobStore,
    journal: Journal,
    sources: Sources,
    pub budgets: BudgetLedger,
    pub scheduler: AdmissionScheduler,
    adapters: HashMap<String, Arc<dyn Adapter>>,
    deferred: bool,
    dispatching: Option<String>,
    cancel_on_accept: bool,
    max_depth: usize,
}
// Shared with the pre-start and shadow projections. The config cache holds
// raw JSON, so strip extensions and insert fields in declaration schema order.
fn declaration(input: &Value, fields: &[&str]) -> Value {
    let mut out = json!({"schemaVersion":1});
    for key in std::iter::once("schemaVersion").chain(fields.iter().copied()) {
        if let Some(value) = input.get(key) {
            out[key] = jsjson::clone_value(value);
        }
    }
    out
}
pub(crate) fn budget_declaration(config: &Value) -> Value {
    declaration(
        &config["budget"],
        &[
            "maxJobs",
            "maxWallClockMs",
            "maxTotalTokens",
            "maxArtifactBytes",
        ],
    )
}
pub(crate) fn concurrency_declaration(config: &Value) -> Value {
    declaration(
        &config["concurrency"],
        &[
            "maxConcurrentJobs",
            "maxConcurrentPerProvider",
            "maxConcurrentPerRepository",
        ],
    )
}

impl JobControlPlane {
    pub fn new(root: &Path, config: &Value, sources: Sources) -> Self {
        Self {
            jobs: IndexMap::new(),
            keys: HashMap::new(),
            store: JobStore::new(root, sources.clone()),
            journal: Journal::new(root),
            budgets: BudgetLedger::new(budget_declaration(config), sources.clone()),
            scheduler: AdmissionScheduler::new(concurrency_declaration(config), sources.clone()),
            sources,
            adapters: HashMap::new(),
            deferred: false,
            dispatching: None,
            cancel_on_accept: false,
            max_depth: config["maxDelegationDepth"].as_u64().unwrap_or(1) as usize,
        }
    }

    pub fn recover(&mut self) -> Result<()> {
        self.jobs = self.store.load()?;
        self.keys.clear();
        for (id, entry) in &mut self.jobs {
            self.keys
                .insert(string(entry, "idempotencyKey")?.to_owned(), id.clone());
            let record = &mut entry["record"];
            if matches!(
                record["lifecycle"]["status"].as_str(),
                Some("queued" | "dispatched" | "running")
            ) {
                let now = self.sources.now();
                record["lifecycle"] = json!({"status":"interrupted","interruptedAt":now,"reason":"Broker restarted; previous runtime ownership is unverifiable and explicit recovery is required"});
                record["updatedAt"] = now.into();
                self.store.append(entry)?;
            }
        }
        Ok(())
    }
    pub(crate) fn entries(&self) -> impl ExactSizeIterator<Item = &Value> {
        self.jobs.values()
    }
    pub(crate) fn project(entry: &Value) -> Value {
        let mut out = json!({});
        copy_fields(&mut out, entry, &["record", "usage", "reportBack"]);
        out
    }
    pub fn snapshot(&self, id: &str) -> Option<Value> {
        self.jobs.get(id).map(Self::project)
    }
    pub fn snapshots(&self) -> IndexMap<String, Value> {
        self.jobs
            .keys()
            .filter_map(|id| self.snapshot(id).map(|job| (id.clone(), job)))
            .collect()
    }
    pub fn report_backs(&self) -> Vec<Value> {
        self.jobs
            .values()
            .filter_map(|j| j.get("reportBack").cloned())
            .collect()
    }
    fn persist(&mut self, id: &str, entry: Value) -> Result<()> {
        // TS mutates the process-local entry before append validation. A
        // rejection leaves it visible to retries until recovery from disk.
        self.jobs.insert(id.into(), entry);
        self.store.append(&self.jobs[id])
    }
    fn emit(&self, kind: &str, data: Value) -> Result<()> {
        self.journal.append(&json!({"id":self.sources.id(),"type":kind,"occurredAt":self.sources.now(),"data":data}))
    }
    pub fn report(&mut self, report: &Value) -> Result<Value> {
        let report = &schema::report(report)?;
        let id = string(report, "jobId")?;
        let reply = |status: &str| Ok(json!({"status":status,"jobId":id}));
        let Some(entry) = self.jobs.get(id) else {
            return reply("unknown-job");
        };
        if entry["record"]["lifecycle"]["status"] == "settled" {
            return reply("already-settled");
        }
        let result = &report["result"];
        let interrupted =
            result["outcome"] == "failed" && result["error"]["code"] == "RUNTIME_INTERRUPTED";
        if interrupted {
            self.interrupt(id, &result["error"]["message"], report)?;
        } else {
            self.settle(id, result, report.get("usage"))?;
        }
        self.pump()?;
        reply(if interrupted {
            "interrupted"
        } else {
            "settled"
        })
    }
    fn interrupt(&mut self, id: &str, reason: &Value, report: &Value) -> Result<()> {
        let mut entry = self.jobs[id].clone();
        let now = self.sources.now();
        let record = &mut entry["record"];
        record["lifecycle"] = json!({"status":"interrupted","interruptedAt":now,"reason":reason});
        record["updatedAt"] = now.into();
        let data = json!({"jobId":id,"provider":record["request"]["provider"],"correlationId":record["correlationId"],"reason":reason});
        copy_fields(&mut entry, report, &["usage"]);
        self.persist(id, entry)?;
        self.emit("job.interrupted", data)?;
        self.release(id);
        Ok(())
    }
    pub fn quarantine(&mut self, id: &str, reason: &str) -> Result<bool> {
        if self.jobs.get(id).is_none_or(|entry| {
            matches!(
                entry["record"]["lifecycle"]["status"].as_str(),
                Some("interrupted" | "settled")
            )
        }) {
            return Ok(false);
        }
        self.interrupt(id, &json!(reason), &Value::Null)?;
        self.pump()?;
        Ok(true)
    }
    fn settle(&mut self, id: &str, result: &Value, usage: Option<&Value>) -> Result<()> {
        let now = self.sources.now();
        let mut entry = self.jobs[id].clone();
        let record = &mut entry["record"];
        record["lifecycle"] = json!({"status":"settled","finishedAt":now,"result":result});
        record["updatedAt"] = json!(now);
        let parent = record["parentJobId"].clone();
        let provider = record["request"]["provider"].clone();
        let has_parent = !parent.is_null() || entry.get("parentSessionId").is_some();
        if let Some(usage) = usage {
            entry["usage"] = usage.clone()
        }
        if has_parent {
            // The live handoff has a different insertion order from the Zod-normalized snapshot.
            let mut rb = json!({"schemaVersion":1,"jobId":id,"correlationId":entry["record"]["correlationId"],"result":result,"state":"pending","attempts":0,"createdAt":now,"updatedAt":now});
            copy_fields(&mut rb, &entry["record"], &["parentJobId"]);
            copy_fields(&mut rb, &entry, &["parentSessionId"]);
            if let Some(usage) = usage {
                rb["usage"] = usage.clone()
            }
            entry["reportBack"] = rb;
        }
        self.persist(id, entry)?;
        self.emit("job.settled",json!({"jobId":id,"provider":provider,"outcome":result["outcome"],"errorCode":result["error"]["code"]}))?;
        if has_parent {
            self.emit(
                "job.reported",
                json!({"jobId":id,"state":"pending","parentJobId":parent}),
            )?
        }
        let (root, _) = self.scope(id);
        self.budgets
            .settle(&root, id, result, usage.unwrap_or(&Value::Null));
        self.release(id);
        Ok(())
    }
    fn release(&mut self, id: &str) {
        self.scheduler.withdraw(id);
        self.scheduler.release(id);
    }
    fn scope(&self, id: &str) -> (String, usize) {
        let mut seen = HashSet::new();
        let mut current = id;
        seen.insert(current);
        while let Some(parent) = self
            .jobs
            .get(current)
            .and_then(|j| j["record"]["parentJobId"].as_str())
        {
            if !seen.insert(parent) {
                break;
            }
            current = parent;
        }
        (current.to_owned(), seen.len() - 1)
    }
    pub fn acknowledge(&mut self, id: &str) -> Result<Value> {
        self.delivery(id, None)
    }
    pub fn fail_report(&mut self, id: &str, reason: &str) -> Result<Value> {
        self.delivery(id, Some(reason))
    }
    fn delivery(&mut self, id: &str, failure: Option<&str>) -> Result<Value> {
        let mut entry = self
            .jobs
            .get(id)
            .filter(|e| e.get("reportBack").is_some())
            .cloned()
            .ok_or_else(|| error("JOB_NOT_FOUND", format!("No report-back for job {id}")))?;
        let rb = &mut entry["reportBack"];
        let mut data = json!({"jobId":id,"parentJobId":rb["parentJobId"]});
        let now = self.sources.now();
        let event = if let Some(reason) = failure {
            rb["state"] = "failed".into();
            rb["attempts"] = (super::number(rb, "attempts") + 1).into();
            rb["lastError"] = reason.into();
            data["attempts"] = rb["attempts"].clone();
            "job.report.failed"
        } else {
            if rb["state"] == "delivered" {
                return Ok(rb.clone());
            }
            rb["state"] = "delivered".into();
            rb["deliveredAt"] = json!(now);
            "job.report.acknowledged"
        };
        rb["updatedAt"] = now.into();
        let result = rb.clone();
        self.persist(id, entry)?;
        self.emit(event, data)?;
        Ok(result)
    }
}
fn copy_fields(out: &mut Value, source: &Value, keys: &[&str]) {
    for &key in keys {
        if let Some(v) = source.get(key) {
            out[key] = v.clone()
        }
    }
}
