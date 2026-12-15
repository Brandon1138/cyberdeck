//! Session and Fleet read models for an immutable copy. No runtime, credential,
//! repository discovery or journal mutation is needed to serve these queries.
mod activity;
mod backfill;
pub(super) mod coordination;
mod fleet;
mod health;
pub(super) mod history;
mod local;
mod pins;
pub(super) mod registry;
mod scout;

use super::{
    context::ReadContext,
    shared::{Shared, iso, now_ms},
};
use crate::jsjson;
use crate::store::{FleetDetachStore, FleetPreferenceStore, FleetPreferences, Result, StoreError};
use activity::Activity;
use coordination::Coordination;
use fleet::Fleet;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use uuid::{Uuid, Variant};

pub(super) fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn number(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default()
}

fn millis(v: &Value) -> Option<i64> {
    jsjson::date_parse_ms(text(v))
}

fn timestamp() -> String {
    iso(now_ms())
}

pub(crate) fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && Uuid::parse_str(value).is_ok_and(|id| {
            id.is_nil()
                || value == "ffffffff-ffff-ffff-ffff-ffffffffffff"
                || id.get_variant() == Variant::RFC4122 && (1..=8).contains(&id.get_version_num())
        })
}

pub(super) fn optional_json(path: &Path) -> Result<jsjson::Document> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(jsjson::document(&String::from_utf8_lossy(&bytes))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(jsjson::Document::default()),
        Err(e) => Err(e.into()),
    }
}

struct Session {
    record: Arc<Value>,
    truth: Value,
}

// Keep the immutable registry once per broker. Serialize only access to the
// mutable segment index, activity reader and Fleet generation, independently.
pub struct Sessions {
    ctx: Arc<ReadContext>,
    catalog: IndexMap<String, Session>,
    pub(crate) shared: Arc<Shared>,
    owners: Vec<Value>,
    legacy: Arc<Vec<Value>>,
    resident: Value,
    preferences: Mutex<FleetPreferenceStore>,
    coordination: Mutex<Option<Arc<Coordination>>>,
    fleet: Mutex<Fleet>,
    pub(crate) fleet_readers: tokio::sync::Semaphore,
    activity: Mutex<Option<Activity>>,
    execution: OnceLock<Value>,
    telemetry: Value,
    config: Arc<jsjson::Document>,
    started_at: String,
    updates: tokio::sync::watch::Sender<u64>,
}

impl Sessions {
    pub fn open(ctx: Arc<ReadContext>) -> Result<Self> {
        Self::from_shared(Shared::new(ctx))
    }

    pub(crate) fn from_shared(shared: Arc<Shared>) -> Result<Self> {
        let ctx = shared.ctx.clone();
        let root = &ctx.state_dir;
        let config = shared.config()?;
        let started_at = iso(shared.started);
        let mut threads = shared.transcript.lock();
        threads.init()?;
        let source = shared.catalog()?;
        let mut bindings = shared.bindings.lock();
        let resident = bindings.resident_state().unwrap_or_default();
        let mut records = source.records.clone();
        let expired = &source.expired;
        if !expired.is_empty()
            && let Ok(mut protected) = bindings.retention_pins()
            && pins::extend(root, &resident, &mut protected).is_ok()
        {
            records.retain(|row| {
                !expired.contains(text(&row["id"])) || protected.contains(text(&row["id"]))
            });
        }
        let owners = bindings.list()?;
        drop(bindings);
        let mut catalog = IndexMap::with_capacity(records.len());
        for mut record in records {
            let id = text(&record["id"]).to_owned();
            let ledger = jsjson::Document(threads.read_completion_ledger(&id)?);
            let scout_completed = record["profile"] == "scout"
                && scout::recover(root, Arc::make_mut(&mut record), &started_at);
            let truth = registry::truth(&record, &ledger, scout_completed);
            catalog.insert(id, Session { record, truth });
        }
        drop(threads);
        let legacy = source.legacy(|id| catalog.contains_key(id));
        Ok(Self {
            updates: tokio::sync::watch::channel(0).0,
            preferences: Mutex::new(FleetPreferenceStore::new(root)),
            telemetry: health::telemetry(root, &config["sentry"]),
            config,
            execution: OnceLock::new(),
            coordination: Mutex::default(),
            activity: Mutex::default(),
            fleet: Mutex::default(),
            fleet_readers: tokio::sync::Semaphore::new(64),
            catalog,
            shared,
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
        Value::Array(
            self.catalog
                .values()
                .map(|s| s.record.as_ref().clone())
                .collect(),
        )
    }

    pub fn record(&self, id: &str) -> Option<&Value> {
        self.catalog.get(id).map(|s| s.record.as_ref())
    }

    pub fn thread_page(&self, id: Option<&str>, after: u64, limit: usize) -> Result<Value> {
        let mut threads = self.shared.transcript.lock();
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
        let value = Arc::new(
            self.shared
                .fleet(|history| Coordination::new(self, history))?,
        );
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
            self.custody()?;
            *cache = Some(
                self.shared
                    .activity(|history| Activity::open(self, history))?,
            );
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
