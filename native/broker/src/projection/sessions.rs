//! Session and Fleet read models over validated generations. No runtime, credential,
//! repository discovery or journal mutation is needed to serve these queries.
mod activity;
mod backfill;
pub(super) mod coordination;
mod fleet;
pub(crate) mod history;
mod pins;
pub(super) mod registry;
mod scout;

use super::{
    context::ReadContext,
    shared::{Cache, Generation, Shared, iso, now_ms},
};
use crate::jsjson;
use crate::store::{FleetDetachStore, FleetPreferenceStore, FleetPreferences, Result, StoreError};
use activity::Activity;
use coordination::Coordination;
use fleet::Fleet;
pub(crate) use fleet::FleetReply;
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
    live: Mutex<Option<Arc<LiveRows>>>,
    preferences: Mutex<FleetPreferenceStore>,
    fleet: Mutex<Fleet>,
    activity: Mutex<Option<((Generation, u64), Activity)>>,
    pub(crate) fleet_readers: tokio::sync::Semaphore,
    updates: tokio::sync::watch::Sender<u64>,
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
    execution: OnceLock<Value>,
    telemetry: Value,
    config: Arc<jsjson::Document>,
    started_at: String,
}

/// One immutable catalog generation. Cloning the Arc lets an unpolled
/// connection wait without a private copy of every launch payload.
pub(crate) struct SessionList(Arc<View>, Arc<LiveRows>);

// Pin membership and durable history first. Overlay only the same generation's
// live rows, without invalidating the transcript projection at PTY frame rate.
struct LiveRows {
    generation: [u64; 2],
    revision: (u64, i64),
    rows: IndexMap<String, Session>,
}

impl SessionList {
    fn rows(&self) -> impl Iterator<Item = (&String, &Session)> {
        self.0
            .catalog
            .iter()
            .map(|(id, row)| (id, self.1.rows.get(id).unwrap_or(row)))
    }
    /// CPU only. Resolve the generation and do all store I/O in list_snapshot.
    pub(crate) fn into_value(self) -> Value {
        Value::Array(
            self.rows()
                .map(|(_, s)| s.record.as_ref().clone())
                .collect(),
        )
    }
}

impl Sessions {
    pub fn open(ctx: Arc<ReadContext>) -> Result<Self> {
        Self::from_shared(Shared::new(ctx))
    }

    pub(crate) fn from_shared(shared: Arc<Shared>) -> Result<Self> {
        Ok(Self {
            current: Mutex::new(View::load(&shared)?),
            live: Default::default(),
            preferences: Mutex::new(FleetPreferenceStore::new(&shared.ctx.state_dir)),
            fleet: Mutex::default(),
            activity: Mutex::default(),
            fleet_readers: tokio::sync::Semaphore::new(64),
            updates: tokio::sync::watch::channel(0).0,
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
        // Shadow recovery interrupts all previously active processes.
        self.shared
            .active_workers
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn list(&self) -> Result<Value> {
        self.list_snapshot().map(SessionList::into_value)
    }

    pub(crate) fn list_snapshot(&self) -> Result<SessionList> {
        let view = self.view()?;
        let cursor = self.cursor();
        let second = now_ms() / 1000;
        let mut cache = self.live.lock();
        if let Some(active) = &*cache
            && active.generation == view.generation
            && active.revision.0 == cursor
            && (active.rows.is_empty() || active.revision.1 == second)
        {
            return Ok(SessionList(view, active.clone()));
        }
        let mut rows = IndexMap::new();
        if let Some(observe) = self.shared.observe.get() {
            for (id, session) in &view.catalog {
                if session.record["exitCode"].is_null()
                    && let Some((record, truth)) = observe(id, &session.record)
                {
                    rows.insert(
                        id.clone(),
                        Session {
                            record: Arc::new(record),
                            truth,
                        },
                    );
                }
            }
        }
        let live = Arc::new(LiveRows {
            generation: view.generation,
            revision: (cursor, second),
            rows,
        });
        *cache = Some(live.clone());
        Ok(SessionList(view, live))
    }

    pub fn record_arc(&self, id: &str) -> Result<Option<Arc<Value>>> {
        Ok(self.view()?.catalog.get(id).map(|s| s.record.clone()))
    }

    /// Admission and reset already hold the binding lock. Loading the
    /// ownership view here would recursively lock it after a grant change.
    pub(crate) fn binding_record(&self, id: &str) -> Result<Option<Arc<Value>>> {
        let source = self.shared.catalog()?;
        Ok(source.records.iter().find(|r| r["id"] == id).cloned())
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
        Ok(Value::Array(self.view()?.custody()?.1.views(now_ms())))
    }

    pub fn ownership(&self) -> Result<Value> {
        Ok(self.view()?.ownership())
    }

    pub fn fleet_snapshot(
        &self,
        version: Option<&str>,
        retained: &mut Option<String>,
    ) -> Result<Value> {
        self.fleet_reply(version, retained)
            .map(FleetReply::into_value)
    }

    pub(crate) fn fleet_reply(
        &self,
        version: Option<&str>,
        retained: &mut Option<String>,
    ) -> Result<FleetReply> {
        let mut fleet = self.fleet.lock();
        let view = self.list_snapshot()?;
        let projects = self.preferences(|p| json!(p.list_projects()))?;
        fleet.read(&view, projects, version, retained, now_ms)
    }

    pub fn local_snapshot(&self, cursor: u64) -> Result<Value> {
        Ok(self.local_reply(cursor)?())
    }

    pub(crate) fn local_reply(&self, cursor: u64) -> Result<impl FnOnce() -> Value + use<>> {
        self.list_snapshot()?.local_reply(cursor)
    }

    pub fn activity(&self, query: Option<(&str, bool, u64, usize)>) -> Result<Value> {
        if let Some(p) = self.shared.publication.get() {
            p.check_cache(&self.shared)?;
        }
        let mut cache = self.activity.lock();
        let revision = self.shared.generation(Cache::Activity);
        let view = self.view()?;
        let mut generation = Generation {
            catalog: view.generation,
            replay: self.shared.generation(Cache::Replay),
        };
        if cache
            .as_ref()
            .is_none_or(|(g, _)| *g != (generation, revision))
        {
            // Keep the last published cursor map even if this refresh fails.
            let prior = cache.as_ref().map(|(_, activity)| activity);
            let reader = self.shared.with_replay(|history, replay| {
                generation.replay = replay;
                coordination::migrate(&view, &mut history.state)?;
                Activity::open(&view, history, prior)
            })?;
            *cache = Some(((generation, revision), reader));
        }
        cache.as_mut().expect("initialized above").1.read(query)
    }

    pub fn execution_health(&self) -> Result<Value> {
        self.view()?.execution_health()
    }

    pub fn telemetry_health(&self) -> Result<Value> {
        Ok(self.view()?.telemetry.clone())
    }
}

impl View {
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

    fn custody(&self) -> Result<(u64, Arc<Coordination>)> {
        let mut cached = self.coordination.lock();
        if let Some((generation, value)) = &*cached {
            if let Some(p) = self.shared.publication.get() {
                p.check_cache(&self.shared)?;
            }
            // A writer may have completed while we waited for publication.
            // Carry the generation of this exact projection into Fleet.
            if *generation == self.shared.generation(Cache::Replay) {
                return Ok((*generation, value.clone()));
            }
        }
        // load() would acquire a SQLite lock and repair permissions in the copy.
        let (generation, value) = self.shared.with_replay(|history, generation| {
            Ok((generation, Arc::new(Coordination::new(self, history)?)))
        })?;
        *cached = Some((generation, value.clone()));
        Ok((generation, value))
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
            let ctx = shared.ctx.clone();
            let root = &ctx.state_dir;
            let started_at = iso(shared.started);
            let mut bindings = shared.bindings.lock();
            let source = shared.catalog()?;
            let config = source.config.clone();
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
                    && scout::recover_report(root, Arc::make_mut(&mut record), &started_at).0;
                let truth = registry::truth(&record, &ledger, scout_completed);
                catalog.insert(id, Session { record, truth });
            }
            drop(threads);
            let legacy = source.legacy(|id| catalog.contains_key(id));
            Ok(Arc::new(Self {
                generation: source.generation,
                telemetry: health::telemetry(root, &config["sentry"]),
                config,
                execution: OnceLock::new(),
                coordination: Mutex::default(),
                catalog,
                shared: shared.clone(),
                owners,
                legacy,
                resident,
                ctx,
                started_at,
            }))
        }
    }
    impl SessionList {
        pub(super) fn local_reply(self, cursor: u64) -> Result<impl FnOnce() -> Value + use<>> {
            let (_, custody) = self.0.custody()?;
            let generated = Value::String(timestamp());
            Ok(move || local::snapshot(&self, &custody, cursor, generated))
        }
    }
    impl View {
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
