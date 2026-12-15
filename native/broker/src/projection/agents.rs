//! Every handler holds one immutable generation of the borrowed projections.
//! Swapping the Arc leaves in-flight readers safe. Cursor fences and independent
//! stores survive a catalog or coordination write.
use super::shared::{
    Generation, Shared, archive_digest, iso, now_ms as now, source_digest, valid_datetime,
};
use crate::jsjson;
use crate::protocol::{MethodResult, RpcError};
use crate::store::{
    self, InstructionStore, OrchestratorNotificationStore, OrchestratorStore, ThreadTranscriptStore,
};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

type Result<T> = std::result::Result<T, RpcError>;
type Rows = IndexMap<String, Value>;
type Lazy<T> = OnceLock<Result<T>>;

pub(crate) struct Agents {
    shared: Arc<Shared>,
    current: Mutex<Arc<view::Agents>>,
}

/// The generation-pinned projection; p2-notify keeps its own per generation.
pub(crate) use view::Agents as AgentsView;
pub(super) use view::{compact, pinned};

impl Agents {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self {
            current: Mutex::new(Arc::new(view::Agents::new(shared.clone()))),
            shared,
        }
    }

    fn view(&self) -> Arc<view::Agents> {
        let mut current = self.current.lock();
        let generation = self.shared.generations();
        if current.generation != generation {
            *current = Arc::new(current.refresh(generation));
        }
        current.clone()
    }

    pub(crate) fn events(&self, p: &Value) -> MethodResult {
        self.events_at(p, now)
    }

    pub(crate) fn events_at(&self, p: &Value, clock: impl Fn() -> i64) -> MethodResult {
        self.view().events_at(p, clock)
    }

    pub(crate) fn retained_sessions(&self) -> Result<Vec<Arc<Value>>> {
        self.view().retained_sessions()
    }
}

// Write-path entry points (p2-jobs, p2-orch) forward to the current view.
impl Agents {
    pub(crate) fn link_control(
        shared: &Arc<Shared>,
        live: &Arc<Mutex<Option<(store::jobs::JobControlPlane, Value)>>>,
    ) {
        view::Agents::link_control(shared, live)
    }
    pub(crate) fn controller_identity(binding: &Value) -> Value {
        view::Agents::controller_identity(binding)
    }
    pub(crate) fn workflow_admission(&self, actor: &str) -> Result<()> {
        self.view().workflow_admission(actor)
    }
    pub(crate) fn workflow_target(&self, binding: &Value, id: &str, owner: bool) -> Result<bool> {
        self.view().workflow_target(binding, id, owner)
    }
    pub(crate) fn resident_generation(
        &self,
        state: &Value,
        actor: Option<&str>,
    ) -> Result<Option<String>> {
        self.view().resident_generation(state, actor)
    }
}

macro_rules! reads {
    ($($method:ident),*) => {
        impl Agents {
            $(pub(crate) fn $method(&self,p:&Value) -> MethodResult {
                self.view().$method(p)
            })*
        }
    }
}
reads!(
    describe,
    instructions,
    peek,
    notifications,
    inspect,
    scout,
    packet,
    threads,
    thread,
    changes,
    participant_runs,
    runs,
    job,
    jobs,
    reports,
    budget,
    queue,
    reconciliation,
    resident
);

#[path = "agents"]
mod view {
    use super::*;
    pub(in crate::projection) use events::{compact, pinned};
    mod actors;
    mod catalog;
    mod control;
    mod events;
    mod migration;
    mod notifications;
    mod packets;
    mod pages;
    mod pins;
    mod records;
    mod scout;
    mod workflows;

    type Cursors = Mutex<HashMap<(String, String, String), u64>>;
    pub(crate) struct Agents {
        pub(super) generation: Generation,
        shared: Arc<Shared>,
        started: i64,
        instructions: Arc<Mutex<InstructionStore>>,
        cursors: Arc<Cursors>,
        catalog: Arc<Lazy<catalog::Catalog>>,
        inbox: Arc<Lazy<notifications::Inbox>>,
        events: Lazy<events::Events>,
        control: Arc<Lazy<control::Control>>,
        runs: Arc<Lazy<Rows>>,
        messages: Arc<Lazy<HashMap<String, Vec<Value>>>>,
    }

    impl Agents {
        pub(super) fn retained_sessions(&self) -> Result<Vec<Arc<Value>>> {
            Ok(self.catalog()?.values().cloned().collect())
        }

        pub(crate) fn new(shared: Arc<Shared>) -> Self {
            Self {
                generation: shared.generations(),
                started: shared.started,
                instructions: Arc::new(Mutex::new(InstructionStore::new(&shared.ctx.state_dir))),
                cursors: Default::default(),
                catalog: Default::default(),
                inbox: Default::default(),
                events: OnceLock::new(),
                control: Default::default(),
                runs: Default::default(),
                messages: Default::default(),
                shared,
            }
        }

        pub(super) fn refresh(&self, generation: Generation) -> Self {
            Self {
                generation,
                catalog: if self.generation.catalog == generation.catalog {
                    self.catalog.clone()
                } else {
                    // Drops retention, recovered Scout state and lazy turn truth.
                    Default::default()
                },
                // Shadow catch-up delivers once. Later renames and handoffs
                // cannot rewrite its recipient, ID, content or cursor. Writable
                // reads are registered separately against the committed feed.
                inbox: match self.inbox.get() {
                    // A failed attempt published no deliveries. Let repaired
                    // input retry catch-up on the next generation.
                    Some(Err(_)) => Default::default(),
                    _ => self.inbox.clone(),
                },
                events: OnceLock::new(),
                shared: self.shared.clone(),
                started: self.started,
                instructions: self.instructions.clone(),
                cursors: self.cursors.clone(),
                control: self.control.clone(),
                runs: self.runs.clone(),
                messages: self.messages.clone(),
            }
        }
        fn root(&self) -> &Path {
            &self.shared.ctx.state_dir
        }
        fn config(&self) -> Result<Arc<jsjson::Document>> {
            self.shared.config().map_err(internal)
        }
        pub(crate) fn instructions(&self, p: &Value) -> MethodResult {
            let rows = self
                .instructions
                .lock()
                .list(p["targetSessionId"].as_str())
                .map_err(store_error)?;
            Ok(Value::Array(rows))
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::projection::{context::ReadContext, shared::Cache};

        #[test]
        fn cursor_fences_outlive_views_and_only_catalog_dependencies_replace_truth() {
            let dir = tempfile::tempdir().unwrap();
            let shared = Shared::new(Arc::new(ReadContext {
                state_dir: dir.path().to_owned(),
            }));
            let agents = super::super::Agents::new(shared.clone());
            let original = agents.view();
            let cursor = ("actor".into(), "thread".into(), "card".into());
            original.cursors.lock().insert(cursor.clone(), 99);
            shared.invalidate(Cache::Replay);
            let replay = agents.view();
            assert!(!Arc::ptr_eq(&original, &replay));
            assert!(Arc::ptr_eq(&original.catalog, &replay.catalog));
            shared.invalidate(Cache::Catalog);
            let catalog = agents.view();
            assert!(!Arc::ptr_eq(&replay.catalog, &catalog.catalog));
            shared.invalidate(Cache::Config);
            let config = agents.view();
            assert!(!Arc::ptr_eq(&catalog.catalog, &config.catalog));
            assert_eq!(config.cursors.lock()[&cursor], 99);
        }
    }
}
fn cached<T>(cell: &Lazy<T>, init: impl FnOnce() -> Result<T>) -> Result<&T> {
    cell.get_or_init(init)
        .as_ref()
        .map_err(|e| RpcError::new(&e.code, &e.message))
}
fn store_error(e: store::StoreError) -> RpcError {
    RpcError::new(e.code(), e.to_string())
}
fn internal(e: impl ToString) -> RpcError {
    RpcError::new("INTERNAL_ERROR", e.to_string())
}
fn code(s: &str) -> RpcError {
    RpcError::new(s, s)
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn num(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default()
}
fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn select(v: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&k| v.get(k).map(|value| (k.to_owned(), value.clone())))
            .collect(),
    )
}
fn extend(out: &mut Value, v: &Value, keys: &[&str]) {
    for &k in keys {
        if let Some(value) = v.get(k) {
            out[k] = jsjson::clone_value(value)
        }
    }
}
fn digest(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}
fn millis(v: &Value) -> i64 {
    jsjson::date_parse_ms(text(v)).unwrap_or_default()
}
fn prefix(s: &str, units: usize) -> String {
    jsjson::utf16_slice(s, 0, Some(units as isize))
}
fn truncate(s: &str, limit: usize) -> String {
    if limit == 0 {
        String::new()
    } else if jsjson::utf16_len(s) <= limit {
        s.to_owned()
    } else {
        format!("{}…", prefix(s, limit - 1))
    }
}
