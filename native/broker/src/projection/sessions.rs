//! Session and Fleet read models for an immutable copy. No runtime, credential,
//! repository discovery or journal mutation is needed to serve these queries.
mod activity;
mod backfill;
mod coordination;
mod fleet;
mod health;
mod history;
mod local;
mod pins;
mod registry;
mod scout;

use super::context::ReadContext;
use crate::store::{
    FleetDetachStore, FleetPreferenceStore, FleetPreferences, OrchestratorStore, Result,
    SessionStore, StoreError, ThreadTranscriptStore,
};
use activity::Activity;
use coordination::Coordination;
use fleet::Fleet;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use time::{OffsetDateTime, format_description::well_known::Rfc3339, macros::format_description};
use uuid::{Uuid, Variant};

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn number(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default()
}

fn millis(v: &Value) -> Option<i64> {
    let date = OffsetDateTime::parse(text(v), &Rfc3339).ok()?;
    Some((date.unix_timestamp_nanos() / 1_000_000) as i64)
}

fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn timestamp() -> String {
    OffsetDateTime::now_utc()
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .expect("UTC time always has date and time components")
}

pub(crate) fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && Uuid::parse_str(value).is_ok_and(|id| {
            id.is_nil()
                || value == "ffffffff-ffff-ffff-ffff-ffffffffffff"
                || id.get_variant() == Variant::RFC4122 && (1..=8).contains(&id.get_version_num())
        })
}

fn optional_json(path: &Path) -> Result<Value> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(e.into()),
    }
}

struct Session {
    record: Value,
    truth: Value,
}

// Keep the immutable registry once per broker. Serialize only access to the
// mutable segment index, activity reader and Fleet generation, independently.
pub struct Sessions {
    ctx: Arc<ReadContext>,
    catalog: IndexMap<String, Session>,
    threads: Mutex<ThreadTranscriptStore>,
    owners: Vec<Value>,
    legacy: Vec<Value>,
    resident: Value,
    preferences: Mutex<FleetPreferenceStore>,
    coordination: Mutex<Option<Arc<Coordination>>>,
    fleet: Mutex<Fleet>,
    pub(crate) fleet_readers: tokio::sync::Semaphore,
    activity: Mutex<Option<Activity>>,
    execution: OnceLock<Value>,
    telemetry: Value,
    container: Option<Value>,
    started_at: String,
    updates: tokio::sync::watch::Sender<u64>,
}

impl Sessions {
    pub fn open(ctx: Arc<ReadContext>) -> Result<Self> {
        let root = &ctx.state_dir;
        let config = optional_json(&root.join("config.json"))?;
        let started_at = timestamp();
        let mut threads = ThreadTranscriptStore::new(root);
        threads.init()?;
        let mut bindings = OrchestratorStore::new(root);
        let mut records = SessionStore::new(root).load()?;
        let resident = bindings.resident_state().unwrap_or_default();
        // Keep all rows when the evidence fence is incomplete. Only open
        // archived objects if there are retirement candidates to check.
        let expired = registry::expired(&records, &config["threadRetention"], now_ms())?;
        if !expired.is_empty()
            && let Ok(mut protected) = bindings.retention_pins()
            && pins::extend(root, &resident, &mut protected).is_ok()
        {
            records.retain(|row| {
                !expired.contains(text(&row["id"])) || protected.contains(text(&row["id"]))
            });
        }
        let owners = bindings.list()?;
        let legacy = records
            .iter()
            .filter(|r| r["kind"] != "orchestrator")
            .map(coordination::legacy_record)
            .collect();
        let mut catalog = IndexMap::with_capacity(records.len());
        for mut record in records {
            let id = text(&record["id"]).to_owned();
            let ledger = threads.read_completion_ledger(&id)?;
            registry::recover(&mut record, &started_at);
            let scout_completed = scout::recover(root, &mut record, &started_at);
            let truth = registry::truth(&record, &ledger, scout_completed);
            catalog.insert(id, Session { record, truth });
        }
        Ok(Self {
            updates: tokio::sync::watch::channel(0).0,
            preferences: Mutex::new(FleetPreferenceStore::new(root)),
            telemetry: health::telemetry(root, &config["sentry"]),
            container: config.get("containerRuntime").cloned(),
            execution: OnceLock::new(),
            coordination: Mutex::default(),
            activity: Mutex::default(),
            fleet: Mutex::default(),
            fleet_readers: tokio::sync::Semaphore::new(64),
            catalog,
            threads: Mutex::new(threads),
            owners,
            legacy,
            resident,
            ctx,
            started_at,
        })
    }

    pub(crate) fn updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.updates.subscribe()
    }

    /// Future registry writers publish only after installing a coherent observation.
    /// Startup recovery precedes subscriptions, so it never synthesizes an update.
    pub fn session_updated(&self) {
        self.updates.send_modify(|cursor| *cursor += 1)
    }

    pub fn cursor(&self) -> u64 {
        *self.updates.borrow()
    }

    pub fn active_workers(&self) -> u64 {
        self.catalog
            .values()
            .filter(|s| {
                s.record["executionState"] == "active" && s.record["kind"] != "orchestrator"
            })
            .count() as u64
    }

    pub fn list(&self) -> Value {
        Value::Array(self.catalog.values().map(|s| s.record.clone()).collect())
    }

    pub fn record(&self, id: &str) -> Option<&Value> {
        self.catalog.get(id).map(|s| &s.record)
    }

    pub fn thread_page(&self, id: Option<&str>, after: u64, limit: usize) -> Result<Value> {
        let mut threads = self.threads.lock();
        match id {
            Some(id) => threads.read(id, after, limit),
            None => threads.changes(after, limit),
        }
    }

    pub fn preferences<T>(&self, select: impl FnOnce(&FleetPreferences) -> T) -> Result<T> {
        self.preferences.lock().select(select)
    }

    pub fn reattach(&self, identity: &str) -> Result<Option<Value>> {
        let store = FleetDetachStore::new(&self.ctx.state_dir);
        let Some(id) = store.latest_session_id(identity)? else {
            return Ok(Some(json!({"status":"none"})));
        };
        let Some(record) = self.record(&id) else {
            return Ok(None);
        };
        let active = record["executionState"] == "active";
        if active
            || !record["exitCode"].is_null()
                && matches!(text(&record["attentionState"]), "interrupted" | "done")
        {
            return Ok(Some(
                json!({"status":"ready","record":record,"requiresResume":!active}),
            ));
        }
        // TS must clear the stale identity here. This would require a write.
        Ok(None)
    }

    fn custody(&self) -> Result<Arc<Coordination>> {
        let mut cached = self.coordination.lock();
        if let Some(value) = &*cached {
            return Ok(value.clone());
        }
        // load() would acquire a SQLite lock and repair permissions in the copy.
        let state = history::History::open(&self.ctx.state_dir)?;
        let value = Arc::new(Coordination::new(self, state)?);
        *cached = Some(value.clone());
        Ok(value)
    }

    pub fn worker_coordination(&self) -> Result<Value> {
        Ok(Value::Array(self.custody()?.views(now_ms())))
    }

    pub fn ownership(&self) -> Value {
        Value::Array(self.owners.iter().map(coordination::owner).collect())
    }

    pub fn fleet_snapshot(
        &self,
        version: Option<&str>,
        retained: &mut Option<String>,
    ) -> Result<Value> {
        self.fleet.lock().read(self, version, retained)
    }

    pub fn local_snapshot(&self, cursor: u64) -> Result<Value> {
        local::snapshot(self, cursor)
    }

    pub fn activity(&self, query: Option<(&str, bool, u64, usize)>) -> Result<Value> {
        let mut cache = self.activity.lock();
        if cache.is_none() {
            let custody = self.custody()?;
            let mut pending = custody.pending.lock();
            let history = pending
                .as_ref()
                .expect("history retained until activity succeeds");
            *cache = Some(Activity::open(self, history)?);
            *pending = None;
        }
        cache.as_mut().expect("initialized above").read(query)
    }

    pub fn execution_health(&self) -> Result<Value> {
        if let Some(value) = self.execution.get() {
            return Ok(value.clone());
        }
        let value = health::execution(self)?;
        let _ = self.execution.set(value.clone());
        Ok(value)
    }

    pub fn telemetry_health(&self) -> Value {
        self.telemetry.clone()
    }
}
