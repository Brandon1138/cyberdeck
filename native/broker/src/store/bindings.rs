pub(crate) mod node;
use super::orchestrator_grants::{parse_binding, parse_with_lineage};
use super::{
    JournalFold, Result, StoreError, ValidatedJournal, list, number, require, string, wire,
};
use indexmap::{IndexMap, IndexSet};
use parking_lot::{Mutex, ReentrantMutex, ReentrantMutexGuard};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};

const RESIDENT: &str = "resident:strigoi";
#[derive(Default)]
struct Bindings {
    latest: IndexMap<String, Value>,
    keys_by_session: HashMap<String, HashSet<String>>,
    legacy_resident: bool,
}
impl Bindings {
    fn remove_index(&mut self, key: &str) -> Result<()> {
        if let Some(old) = self.latest.get(key) {
            let id = string(old, "sessionId")?;
            if let Some(keys) = self.keys_by_session.get_mut(id) {
                keys.remove(key);
                if keys.is_empty() {
                    self.keys_by_session.remove(id);
                }
            }
        }
        Ok(())
    }

    fn find(&self, id: &str) -> Option<&Value> {
        let keys = self.keys_by_session.get(id)?;
        if keys.len() == 1 {
            return self.latest.get(keys.iter().next()?);
        }
        // A rebind must not change first-binding order for legacy duplicates.
        self.latest.values().find(|row| row["sessionId"] == id)
    }
}
struct Ordinary;
impl JournalFold for Ordinary {
    type State = Bindings;
    fn fold(&self, state: &mut Bindings, line: &str, _: usize) -> Result<()> {
        if wire::trim(line).is_empty() {
            return Ok(());
        }
        let raw = crate::jsjson::document(line).map_err(|e| {
            StoreError::diagnostic("STORE_CORRUPT", super::replay::syntax(line, &e), None)
        })?;
        if raw["key"] == RESIDENT || raw["kind"] == "resident" {
            state.legacy_resident = true;
        } else if let Ok(reset) = wire::parse("reset", &raw) {
            let key = string(&reset, "key")?;
            state.remove_index(key)?;
            state.latest.shift_remove(key);
        } else {
            let row = parse_binding(&raw)?;
            let key = string(&row, "key")?.to_owned();
            state.remove_index(&key)?;
            state
                .keys_by_session
                .entry(string(&row, "sessionId")?.to_owned())
                .or_default()
                .insert(key.clone());
            state.latest.insert(key, row);
        }
        Ok(())
    }
}

struct Resident {
    state: Value,
    mutations: super::seen_ids::SeenIds,
    pins: IndexSet<String>,
}
impl Default for Resident {
    fn default() -> Self {
        Self {
            state: json!({"schemaVersion":1,"revision":0,"desired":"disabled","incarnation":0,
                "retainedSessionIds":[],"updatedAt":"1970-01-01T00:00:00.000Z"}),
            mutations: Default::default(),
            pins: Default::default(),
        }
    }
}
struct ResidentFold;
impl JournalFold for ResidentFold {
    type State = Resident;
    fn fold(&self, state: &mut Resident, line: &str, _: usize) -> Result<()> {
        if line.is_empty() {
            return Ok(());
        }
        let mut row = parse_with_lineage("resident", &*crate::jsjson::document(line)?)?;
        let next = row["state"].take();
        let expected = number(&state.state, "revision");
        require(
            number(&row, "revision") == expected + 1
                && row["revision"] == next["revision"]
                && state.mutations.insert(string(&row, "mutationId")?)?
                && row["requestHash"]
                    == wire::digest(wire::stringify(&json!({"expected":expected,"next":next}))?),
        )?;
        validate_advance(&state.state, &next)?;
        let transition = &next["transition"];
        for id in list(&next, "retainedSessionIds")
            .iter()
            .chain([
                &next["activeBinding"]["sessionId"],
                &transition["predecessor"]["sessionId"],
                &transition["successor"]["sessionId"],
            ])
            .filter_map(Value::as_str)
        {
            state.pins.insert(id.to_owned());
        }
        state.state = next;
        Ok(())
    }
}

fn validate_advance(previous: &Value, next: &Value) -> Result<()> {
    let old = number(previous, "incarnation");
    let new = number(next, "incarnation");
    let old_binding = &previous["activeBinding"];
    let binding = &next["activeBinding"];
    let transition = &next["transition"];
    require(
        new >= old
            && (next["desired"] != "enabled" || next.get("selection").is_some())
            && binding.is_null() == next["activeGeneration"].is_null(),
    )?;
    for t in next
        .get("transition")
        .into_iter()
        .chain(list(next, "successionHistory"))
    {
        require(
            (t["predecessor"].is_null()
                || t["predecessor"]["incarnation"] == t["expectedIncarnation"])
                && (t["successor"].is_null()
                    || number(&t["successor"], "incarnation") > number(t, "expectedIncarnation")),
        )?;
    }
    for receipt in list(next, "continuityReceipts") {
        if let Some(adoption) = receipt.get("adoption") {
            let ids = list(adoption, "handledSourceIds");
            let account = string(adoption, "account")?;
            require(
                crate::jsjson::node_utf8(account).len() <= 32768
                    && !wire::trim(account).is_empty()
                    && ids
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<HashSet<_>>()
                        .len()
                        == ids.len(),
            )?;
        }
    }
    require(
        transition.is_null()
            || next["incarnation"] == transition["expectedIncarnation"]
            || next["incarnation"] == transition["successor"]["incarnation"],
    )?;
    if binding.is_null() {
        return Ok(());
    }
    require(
        binding["kind"] == "resident"
            && binding["key"] == RESIDENT
            && binding["scope"]["kind"] == "fleet"
            && binding["resident"]["incarnation"] == next["incarnation"]
            && binding["grant"]["subjectSessionId"] == binding["sessionId"]
            && binding["grant"]["scope"]["kind"] == "fleet",
    )?;
    for identity in [&transition["predecessor"], &transition["successor"]] {
        require(
            identity["incarnation"] != next["incarnation"]
                || identity["sessionId"] == binding["sessionId"]
                    && identity["generation"] == next["activeGeneration"],
        )?;
    }
    if binding["sessionId"] != old_binding["sessionId"] || old != new {
        require(next["desired"] == "enabled" && new == old + 1)?;
        if old > 0 {
            require(
                transition["phase"] == "committed"
                    && transition["expectedIncarnation"] == old
                    && transition["predecessor"]["incarnation"] == old
                    && (old_binding.is_null()
                        || transition["predecessor"]["sessionId"] == old_binding["sessionId"])
                    && transition["successor"]["sessionId"] == binding["sessionId"]
                    && transition["successor"]["incarnation"] == new
                    && !next["latestPacket"].is_null()
                    && transition["packet"] == next["latestPacket"],
            )?;
        }
    }
    Ok(())
}

type Authorities = HashMap<PathBuf, Weak<ReentrantMutex<()>>>;
static AUTHORITIES: LazyLock<Mutex<Authorities>> = LazyLock::new(Mutex::default);

/// Resolve aliases even when the last components have yet to be created.
fn canonical(path: &Path) -> Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        if component == std::path::Component::ParentDir {
            resolved.pop();
        } else {
            resolved.push(component);
        }
    }
    let mut missing = vec![];
    let mut existing = resolved.as_path();
    loop {
        match existing.canonicalize() {
            Ok(mut root) => {
                root.extend(missing.into_iter().rev());
                return Ok(root);
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound && existing.file_name().is_some() =>
            {
                missing.push(existing.file_name().expect("checked above"));
                existing = existing.parent().expect("absolute child");
            }
            Err(e) => return Err(node::failure(e.into(), "realpath", Some(existing))),
        }
    }
}

pub struct OrchestratorStore {
    state: PathBuf,
    ordinary: ValidatedJournal<Ordinary>,
    resident: ValidatedJournal<ResidentFold>,
}
impl OrchestratorStore {
    pub fn new(state: &Path) -> Self {
        let dir = state.join("orchestration");
        Self {
            state: state.into(),
            ordinary: ValidatedJournal::new(dir.join("bindings.jsonl"), Ordinary),
            resident: ValidatedJournal::new(dir.join("strigoi/records.jsonl"), ResidentFold),
        }
    }
    /// Attention must classify activation reentry before reserving its
    /// per-controller queue. A detached thread never inherits ownership.
    pub fn binding_authority_held(state: &Path) -> Result<bool> {
        let key = canonical(state)?;
        Ok(AUTHORITIES
            .lock()
            .get(&key)
            .and_then(Weak::upgrade)
            .is_some_and(|authority| authority.is_owned_by_current_thread()))
    }

    /// Shared by ordinary, resident and evidence transactions. Only run
    /// synchronous work on this blocking thread. Acquire admission first.
    pub fn with_binding_authority<T>(state: &Path, work: impl FnOnce() -> T) -> Result<T> {
        let authority = Self::authority(state)?;
        let guard = authority.lock();
        let value = work();
        ReentrantMutexGuard::unlock_fair(guard);
        Ok(value)
    }

    pub(crate) fn authority(state: &Path) -> Result<Arc<ReentrantMutex<()>>> {
        Ok(Self::canonical_authority(canonical(state)?))
    }

    pub(crate) fn canonical_authority(key: PathBuf) -> Arc<ReentrantMutex<()>> {
        Self::gate(key, &AUTHORITIES)
    }

    fn gate(key: PathBuf, table: &Mutex<Authorities>) -> Arc<ReentrantMutex<()>> {
        let mut map = table.lock();
        map.retain(|_, slot| slot.strong_count() != 0);
        let slot = map.entry(key).or_default();
        slot.upgrade().unwrap_or_else(|| {
            let lock = Arc::new(ReentrantMutex::new(()));
            *slot = Arc::downgrade(&lock);
            lock
        })
    }

    // Projection readers enter with a registry cache mutex already held. They
    // must not wait behind a writer that calls back into that same cache. Fence
    // physical reads against both journals' write+sync sections independently
    // of the longer reentrant mutation/observer transaction.
    pub(crate) fn snapshot_gate(state: &Path) -> Result<Arc<ReentrantMutex<()>>> {
        static SNAPSHOTS: LazyLock<Mutex<Authorities>> = LazyLock::new(Mutex::default);
        Ok(Self::gate(canonical(state)?, &SNAPSHOTS))
    }

    fn read_snapshot<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let gate = Self::snapshot_gate(&self.state)?;
        let _hold = gate.lock();
        work(self)
    }

    pub fn with_authority<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> Result<T> {
        Self::with_binding_authority(&self.state.clone(), || work(self))
    }

    pub fn put(&mut self, binding: &Value) -> Result<()> {
        let row = parse_binding(binding)?;
        if row["kind"] == "resident" || row["key"] == RESIDENT {
            return Err(resident_cas_required());
        }
        let key = string(&row, "key")?;
        let id = string(&row, "sessionId")?;
        self.with_authority(|store| {
            let established = store.read_ordinary(|b| {
                b.latest.get(key).is_some_and(|v| v["sessionId"] == id)
                    && b.keys_by_session
                        .get(id)
                        .is_some_and(|keys| keys.len() == 1)
            })?;
            if established {
                // A corrupt resident shard must not disable unrelated existing grants.
                store.check_session(id)?;
            } else if store.resident()?.is_some_and(|r| r["sessionId"] == id) {
                return Err(StoreError::diagnostic(
                    "STRIGOI_SESSION_CONFLICT",
                    "Resident session conflicts with ordinary binding",
                    None,
                ));
            }
            // No CAS token or tail rewrite in the ordinary TS journal.
            store.read_snapshot(|s| s.append_ordinary(&row))
        })?
    }

    pub fn reset(&mut self, key: &str, at: &str) -> Result<()> {
        if key == RESIDENT {
            return Err(resident_cas_required());
        }
        let row = wire::parse(
            "reset",
            &json!({"recordType":"reset","key":key,"resetAt":at}),
        )?;
        self.with_authority(|s| s.read_snapshot(|s| s.append_ordinary(&row)))?
    }

    fn select_resident<T>(&mut self, select: impl FnOnce(&Resident) -> T) -> Result<T> {
        let (active, value) = self
            .resident
            .read_reconciled(|s| {
                (
                    s.state["activeBinding"]["sessionId"]
                        .as_str()
                        .map(str::to_owned),
                    select(s),
                )
            })
            .map(|pair| pair.0)
            .map_err(|e| {
                StoreError::diagnostic(
                    "STRIGOI_CORRUPT_STATE",
                    match e {
                        StoreError::Invalid(_) | StoreError::Json(_) => "Invalid resident journal",
                        _ => "Resident journal unavailable or invalid",
                    },
                    None,
                )
            })?;
        self.read_ordinary(|b| {
            if b.legacy_resident {
                return Err(StoreError::diagnostic(
                    "STRIGOI_CORRUPT_STATE",
                    "Resident record in legacy binding journal",
                    None,
                ));
            }
            if let Some(id) = &active
                && b.keys_by_session.contains_key(id)
            {
                return Err(StoreError::diagnostic(
                    "STRIGOI_SESSION_CONFLICT",
                    "Resident session conflicts with ordinary binding",
                    None,
                ));
            }
            Ok(value)
        })?
    }
    fn resident(&mut self) -> Result<Option<Value>> {
        self.select_resident(|s| s.state.get("activeBinding").cloned())
    }
    pub fn resident_state(&mut self) -> Result<Value> {
        self.read_snapshot(|s| s.select_resident(|r| r.state.clone()))
    }
    pub fn retention_pins(&mut self) -> Result<IndexSet<String>> {
        self.read_snapshot(|s| s.select_resident(|r| r.pins.clone()))
    }
    pub fn list(&mut self) -> Result<Vec<Value>> {
        self.read_snapshot(Self::list_locked)
    }
    fn list_locked(&mut self) -> Result<Vec<Value>> {
        let mut rows: Vec<_> = self.read_ordinary(|b| b.latest.values().cloned().collect())?;
        match self.resident() {
            Ok(Some(r)) => rows.push(r),
            Ok(None)
            | Err(StoreError::Diagnostic {
                code: "STRIGOI_CORRUPT_STATE",
                ..
            }) => {}
            Err(StoreError::Diagnostic {
                code: "STRIGOI_SESSION_CONFLICT",
                ..
            }) => {
                let id = self
                    .resident
                    .read_selected(|s| s.state["activeBinding"]["sessionId"].clone())?;
                rows.retain(|row| row["sessionId"] != id);
            }
            Err(other) => return Err(other),
        }
        Ok(rows)
    }
    fn check_session(&mut self, id: &str) -> Result<()> {
        match self.resident() {
            Ok(_)
            | Err(StoreError::Diagnostic {
                code: "STRIGOI_CORRUPT_STATE",
                ..
            }) => {}
            Err(StoreError::Diagnostic {
                code: "STRIGOI_SESSION_CONFLICT",
                ..
            }) if self
                .resident
                .read_selected(|s| s.state["activeBinding"]["sessionId"] != id)? => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
    pub fn get(&mut self, key: &str) -> Result<Option<Value>> {
        self.read_snapshot(|s| s.get_locked(key))
    }
    fn get_locked(&mut self, key: &str) -> Result<Option<Value>> {
        if key == RESIDENT {
            return self.resident();
        }
        match self.read_ordinary(|b| b.latest.get(key).cloned())? {
            Some(row) => {
                self.check_session(string(&row, "sessionId")?)?;
                Ok(Some(row))
            }
            None => Ok(None),
        }
    }
    pub fn find_by_session_id(&mut self, id: &str) -> Result<Option<Value>> {
        self.read_snapshot(|s| s.find_locked(id))
    }
    fn find_locked(&mut self, id: &str) -> Result<Option<Value>> {
        match self.read_ordinary(|b| b.find(id).cloned())? {
            Some(row) => {
                self.check_session(string(&row, "sessionId")?)?;
                Ok(Some(row))
            }
            None => Ok(self.resident()?.filter(|r| r["sessionId"] == id)),
        }
    }
}

fn resident_cas_required() -> StoreError {
    StoreError::diagnostic(
        "INTERNAL_ERROR",
        "Resident binding requires Strigoi CAS",
        None,
    )
}
