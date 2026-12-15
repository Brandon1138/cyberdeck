//! Session and Fleet read models over validated generations. No runtime, credential,
//! repository discovery or journal mutation is needed to serve these queries.
mod activity;
mod backfill;
pub(super) mod coordination;
mod fleet;
pub(super) mod history;
mod pins;
pub(super) mod registry;
mod scout;

use super::{
    context::ReadContext,
    shared::{Cache, Shared, iso, now_ms},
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

// Keep subscription identity and the published Fleet base across rebuilds.
// An in-flight reader holds its own Arc, never a borrow into a mutable cache.
pub struct Sessions {
    pub(crate) shared: Arc<Shared>,
    current: Mutex<Arc<View>>,
    preferences: Mutex<FleetPreferenceStore>,
    fleet: Mutex<Fleet>,
    pub(crate) fleet_readers: tokio::sync::Semaphore,
    updates: tokio::sync::watch::Sender<u64>,
    borrowed: OnceLock<Box<Borrowed>>,
}

// The original session.launchRecord adapter returns &Value tied to Sessions.
// Intern only versions actually lent through that API, never a whole catalog.
// P2-MERGE(p2-fleet): use record_arc in Model::session and remove this bridge
// once that adapter can return Arc<Value> instead of a registry-long borrow.
struct Borrowed {
    digest: [u8; 32],
    record: Arc<Value>,
    children: [OnceLock<Box<Borrowed>>; 2],
}

struct View {
    generation: [u64; 2],
    ctx: Arc<ReadContext>,
    shared: Arc<Shared>,
    catalog: IndexMap<String, Session>,
    owners: Vec<Value>,
    legacy: Arc<Vec<Value>>,
    resident: Value,
    coordination: Mutex<Option<(u64, Arc<Coordination>)>>,
    activity: Mutex<Option<(u64, Activity)>>,
    execution: OnceLock<Value>,
    telemetry: Value,
    config: Arc<jsjson::Document>,
    started_at: String,
}

impl Sessions {
    pub fn open(ctx: Arc<ReadContext>) -> Result<Self> {
        Self::from_shared(Shared::new(ctx))
    }

    pub(crate) fn from_shared(shared: Arc<Shared>) -> Result<Self> {
        Ok(Self {
            current: Mutex::new(View::load(&shared)?),
            preferences: Mutex::new(FleetPreferenceStore::new(&shared.ctx.state_dir)),
            fleet: Mutex::default(),
            fleet_readers: tokio::sync::Semaphore::new(64),
            updates: tokio::sync::watch::channel(0).0,
            borrowed: OnceLock::new(),
            shared,
        })
    }

    fn view(&self) -> Result<Arc<View>> {
        let mut current = self.current.lock();
        if current.generation != self.shared.generations().catalog {
            *current = View::load(&self.shared)?;
        }
        Ok(current.clone())
    }

    pub(crate) fn ensure_current(&self) -> Result<()> {
        self.view().map(drop)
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
        self.view().map_or(0, |v| v.active_workers())
    }

    pub fn list(&self) -> Value {
        self.view().map_or_else(|_| json!([]), |v| v.list())
    }

    pub fn record_arc(&self, id: &str) -> Result<Option<Arc<Value>>> {
        Ok(self.view()?.catalog.get(id).map(|s| s.record.clone()))
    }

    pub fn record(&self, id: &str) -> Option<&Value> {
        self.borrow_record(self.record_arc(id).ok()??)
    }

    /// Admission and reset already hold the binding lock. Loading the
    /// ownership view here would recursively lock it after a grant change.
    /// The recovered catalog supplies the lifecycle fields directly.
    pub(crate) fn binding_record(&self, id: &str) -> Option<&Value> {
        let source = self.shared.catalog().ok()?;
        let record = source.records.iter().find(|r| r["id"] == id)?;
        self.borrow_record(record.clone())
    }

    fn borrow_record(&self, record: Arc<Value>) -> Option<&Value> {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(jsjson::stringify(&record).ok()?).into();
        let mut slot = &self.borrowed;
        loop {
            let item = slot.get_or_init(|| {
                Box::new(Borrowed {
                    digest,
                    record: record.clone(),
                    children: Default::default(),
                })
            });
            if item.digest == digest && item.record == record {
                return Some(&item.record);
            }
            slot = &item.children[usize::from(digest > item.digest)];
        }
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
        self.view()?.reattach(identity)
    }

    pub fn worker_coordination(&self) -> Result<Value> {
        Ok(Value::Array(self.view()?.custody()?.views(now_ms())))
    }

    pub fn ownership(&self) -> Value {
        self.view().map_or_else(|_| json!([]), |v| v.ownership())
    }

    pub fn fleet_snapshot(
        &self,
        version: Option<&str>,
        retained: &mut Option<String>,
    ) -> Result<Value> {
        let mut fleet = self.fleet.lock();
        let view = self.view()?;
        let projects = self.preferences(|p| json!(p.list_projects()))?;
        fleet.read(&view, projects, version, retained)
    }

    pub fn local_snapshot(&self, cursor: u64) -> Result<Value> {
        self.view()?.local_snapshot(cursor)
    }

    pub fn activity(&self, query: Option<(&str, bool, u64, usize)>) -> Result<Value> {
        let view = self.view()?;
        let mut cache = view.activity.lock();
        let generation = self.shared.generation(Cache::Replay);
        if cache.as_ref().is_none_or(|(g, _)| *g != generation) {
            *cache = None;
            let reader = self.shared.with_replay(|history| {
                coordination::migrate(&view, &mut history.state)?;
                Activity::open(&view, history)
            })?;
            *cache = Some((generation, reader));
        }
        cache.as_mut().expect("initialized above").1.read(query)
    }

    pub fn execution_health(&self) -> Result<Value> {
        self.view()?.execution_health()
    }

    pub fn telemetry_health(&self) -> Value {
        self.view()
            .map_or_else(|_| json!({"degraded":true}), |v| v.telemetry.clone())
    }
}

impl View {
    fn active_workers(&self) -> u64 {
        self.catalog
            .values()
            .filter(|s| {
                s.record["executionState"] == "active" && s.record["kind"] != "orchestrator"
            })
            .count() as u64
    }

    fn list(&self) -> Value {
        Value::Array(
            self.catalog
                .values()
                .map(|s| s.record.as_ref().clone())
                .collect(),
        )
    }

    fn record(&self, id: &str) -> Option<&Value> {
        self.catalog.get(id).map(|s| s.record.as_ref())
    }

    fn reattach(&self, identity: &str) -> Result<Option<Value>> {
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
        let generation = self.shared.generation(Cache::Replay);
        if let Some((g, value)) = &*cached
            && *g == generation
        {
            return Ok(value.clone());
        }
        // load() would acquire a SQLite lock and repair permissions in the copy.
        let value = Arc::new(
            self.shared
                .with_replay(|history| Coordination::new(self, history))?,
        );
        *cached = Some((generation, value.clone()));
        Ok(value)
    }

    fn ownership(&self) -> Value {
        Value::Array(self.owners.iter().map(coordination::owner).collect())
    }
}

// Both helpers operate on a single recovered catalog, even across a write.
#[path = "sessions"]
mod view {
    use super::View as Sessions;
    use super::*;
    mod health;
    mod local;
    impl View {
        pub(super) fn load(shared: &Arc<Shared>) -> Result<Arc<Self>> {
            for _ in 0..3 {
                let generation = shared.generations().catalog;
                let result = Self::build(shared.clone(), generation);
                if generation == shared.generations().catalog {
                    return result.map(Arc::new);
                }
            }
            Err(StoreError::Changed("Session catalog changed"))
        }
        fn build(shared: Arc<Shared>, generation: [u64; 2]) -> Result<Self> {
            let ctx = shared.ctx.clone();
            let root = &ctx.state_dir;
            let config = shared.config()?;
            let started_at = iso(shared.started);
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
            // Do not nest the binding and transcript locks. Binding and
            // retention writers can invalidate catalog state after commit.
            let mut threads = shared.transcript.lock();
            threads.init()?;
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
                generation,
                telemetry: health::telemetry(root, &config["sentry"]),
                config,
                execution: OnceLock::new(),
                coordination: Mutex::default(),
                activity: Mutex::default(),
                catalog,
                shared,
                owners,
                legacy,
                resident,
                ctx,
                started_at,
            })
        }

        pub(super) fn local_snapshot(&self, cursor: u64) -> Result<Value> {
            local::snapshot(self, cursor)
        }

        pub(super) fn execution_health(&self) -> Result<Value> {
            if let Some(value) = self.execution.get() {
                return Ok(value.clone());
            }
            let value = health::execution(self)?;
            let _ = self.execution.set(value.clone());
            Ok(value)
        }
    }
}
