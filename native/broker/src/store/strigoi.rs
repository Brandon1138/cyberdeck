//! Strigoi's canonical log, immutable evidence and admission fences.
//! Call from blocking threads only. No provider runtime is needed to commit intent.
use super::{
    JournalFold, Result, StoreError, ValidatedJournal, files, list, number, require, string, wire,
};
use crate::jsjson;
use base64::{Engine, engine::general_purpose::STANDARD};
use indexmap::IndexSet;
use parking_lot::{Mutex, ReentrantMutex};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Weak},
};
use uuid::Uuid;

use super::jobs::schema::uuid as valid_uuid;
mod archive;
mod artifact;
mod errors;
pub(crate) use errors::rpc_code;
mod evidence;
mod observation;
mod packets;
mod prompt;
#[cfg(test)]
mod reader_tests;
mod readers;
mod recovery;
mod schema;
mod sources;
mod turns;
pub use evidence::StartupEvidence;
pub use packets::references;
pub use prompt::Turn;
pub use sources::instruction_session_ids;
pub(crate) use sources::sealed_record;
pub use turns::recovery_checkpoint;

pub trait Environment: Send + Sync {
    /// Phase 3 supplies provider-native transcript observation. Never follow
    /// absolute paths from a copied binding or infer a new provider root.
    fn capture_native(&self, store: &StrigoiStore, session: &Value) -> Result<()> {
        let id = string(session, "id")?;
        let provider = string(session, "provider")?;
        if matches!(provider, "claude" | "codex")
            && store
                .root
                .join(format!("threads/{provider}-conversations/{id}.json"))
                .try_exists()?
        {
            // An offline reader has not observed absence. Only an injected
            // provider that positively observed a missing original can return
            // NATIVE_SOURCE_MISSING and allow fallback to its archived copy.
            return Err(plain("STRIGOI_NATIVE_SOURCE_UNAVAILABLE"));
        }
        Ok(())
    }
    /// A native observation can justify waiting, never another submission.
    /// The runtime must verify generation, availability, working/idle activity
    /// and occurrence time against the rendered receipt and session start.
    fn native_turn_observed(&self, _identity: &Value, _rendered: &Value) -> bool {
        false
    }
    fn preparation_ms(&self, started: std::time::Instant) -> f64 {
        started.elapsed().as_secs_f64() * 1000.
    }
    fn now(&self) -> String {
        time::OffsetDateTime::now_utc()
            .format(time::macros::format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
            ))
            .expect("UTC timestamp")
    }
    fn uuid(&self) -> String {
        Uuid::new_v4().to_string()
    }
}
#[cfg(test)]
thread_local! {
    // Deterministic evidence metadata for stores composed indirectly by the feed.
    pub(crate) static NEXT_WRITER_ENV: std::cell::RefCell<Option<Arc<dyn Environment>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static RESIDENT_SYNC_FAILURES: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}
fn sync_records(path: &Path) -> Result<()> {
    #[cfg(test)]
    if RESIDENT_SYNC_FAILURES.get() != 0 {
        RESIDENT_SYNC_FAILURES.set(RESIDENT_SYNC_FAILURES.get() - 1);
        return Err(StoreError::Io(std::io::Error::other(
            "injected resident sync failure",
        )));
    }
    files::sync_private_file(path)
}
pub struct System;
impl Environment for System {}

#[derive(Default)]
struct Authority {
    serial: Arc<ReentrantMutex<()>>,
    checkpoints: Mutex<HashMap<String, Weak<Mutex<()>>>>,
    deleting: Mutex<HashSet<String>>,
    held: std::sync::atomic::AtomicBool,
    readers: std::sync::OnceLock<Arc<readers::Readers>>,
}
static OWNERS: LazyLock<Mutex<HashMap<PathBuf, Weak<Authority>>>> = LazyLock::new(Default::default);

fn canonical(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonical(parent).join(name),
        _ => path.to_owned(),
    }
}

fn diagnostic(code: &'static str, message: impl Into<String>) -> StoreError {
    StoreError::diagnostic(code, message, None)
}
fn plain(message: &'static str) -> StoreError {
    diagnostic("INTERNAL_ERROR", message)
}
fn hash(value: &Value) -> Result<String> {
    Ok(wire::digest(jsjson::stringify(value)?))
}
fn referenced(state: &Value) -> impl Iterator<Item = &str> {
    list(state, "retainedSessionIds")
        .iter()
        .chain([
            &state["activeBinding"]["sessionId"],
            &state["transition"]["predecessor"]["sessionId"],
            &state["transition"]["successor"]["sessionId"],
        ])
        .filter_map(Value::as_str)
}

struct Resident {
    state: Value,
    mutations: HashMap<String, (String, Value)>,
    pins: IndexSet<String>,
    tail: Vec<u8>,
}
impl Default for Resident {
    fn default() -> Self {
        Self {
            state: json!({"schemaVersion":1,"revision":0,"desired":"disabled","incarnation":0,
            "retainedSessionIds":[],"updatedAt":"1970-01-01T00:00:00.000Z"}),
            mutations: HashMap::new(),
            pins: IndexSet::new(),
            tail: Vec::new(),
        }
    }
}
struct Records;
impl JournalFold for Records {
    type State = Resident;
    fn fold(&self, state: &mut Resident, line: &str, _: usize) -> Result<()> {
        if line.is_empty() {
            return Ok(());
        }
        let mut apply = || -> Result<()> {
            let mut row = wire::parse("resident", &*jsjson::document(line)?)?;
            let next = row["state"].take();
            let expected = number(&state.state, "revision");
            let id = string(&row, "mutationId")?;
            require(
                number(&row, "revision") == expected + 1
                    && row["revision"] == next["revision"]
                    && !state.mutations.contains_key(id)
                    && row["requestHash"] == hash(&json!({"expected":expected,"next":next}))?,
            )?;
            validate(&next)?;
            advance(&state.state, &next)?;
            state.pins.extend(referenced(&next).map(str::to_owned));
            state.mutations.insert(
                id.to_owned(),
                (string(&row, "requestHash")?.to_owned(), next.clone()),
            );
            state.state = next;
            Ok(())
        };
        (apply)().map_err(|_| diagnostic("STRIGOI_CORRUPT_STATE", "Invalid resident journal"))
    }
    fn tail(&self, state: &mut Resident, bytes: &[u8]) -> Result<()> {
        state.tail = bytes.to_vec();
        Ok(())
    }
}

// Refinements on Zod objects that do not appear in the generated structural schema.
fn validate(next: &Value) -> Result<()> {
    let b = &next["activeBinding"];
    let t = &next["transition"];
    require(
        (next["desired"] != "enabled" || next.get("selection").is_some())
            && b.is_null() == next["activeGeneration"].is_null()
            && (t.is_null()
                || t["expectedIncarnation"] == next["incarnation"]
                || t["successor"]["incarnation"] == next["incarnation"]),
    )?;
    for transition in next
        .get("transition")
        .into_iter()
        .chain(list(next, "successionHistory"))
    {
        require(
            (transition["predecessor"].is_null()
                || transition["predecessor"]["incarnation"] == transition["expectedIncarnation"])
                && (transition["successor"].is_null()
                    || number(&transition["successor"], "incarnation")
                        > number(transition, "expectedIncarnation")),
        )?;
    }
    for receipt in list(next, "continuityReceipts") {
        if let Some(adoption) = receipt.get("adoption") {
            let account = string(adoption, "account")?;
            let ids = list(adoption, "handledSourceIds");
            require(
                !wire::trim(account).is_empty()
                    && jsjson::node_utf8(account).len() <= 32768
                    && ids
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<HashSet<_>>()
                        .len()
                        == ids.len(),
            )?;
        }
    }
    if !b.is_null() {
        require(
            b["kind"] == "resident"
                && b["key"] == "resident:strigoi"
                && b["scope"]["kind"] == "fleet"
                && b["grant"]["scope"]["kind"] == "fleet"
                && b["grant"]["subjectSessionId"] == b["sessionId"]
                && b["resident"]["incarnation"] == next["incarnation"],
        )?;
        for id in [&t["predecessor"], &t["successor"]] {
            require(
                id["incarnation"] != next["incarnation"]
                    || (id["sessionId"] == b["sessionId"]
                        && id["generation"] == next["activeGeneration"]),
            )?;
        }
    }
    Ok(())
}
fn advance(prev: &Value, next: &Value) -> Result<()> {
    let old = number(prev, "incarnation");
    let new = number(next, "incarnation");
    if new < old {
        return Err(plain("Resident incarnation regressed"));
    }
    let b = &next["activeBinding"];
    let previous = &prev["activeBinding"];
    if b.is_null() || (b["sessionId"] == previous["sessionId"] && old == new) {
        return Ok(());
    }
    if next["desired"] != "enabled" || new != old + 1 {
        return Err(plain("Invalid resident activation"));
    }
    let t = &next["transition"];
    if old > 0
        && (t["phase"] != "committed"
            || t["expectedIncarnation"] != old
            || t["predecessor"]["incarnation"] != old
            || (!previous.is_null() && t["predecessor"]["sessionId"] != previous["sessionId"])
            || t["successor"]["sessionId"] != b["sessionId"]
            || t["successor"]["incarnation"] != new
            || t["packet"].is_null()
            || t["packet"] != next["latestPacket"])
    {
        return Err(plain("Incomplete resident cutover"));
    }
    Ok(())
}

pub struct StrigoiStore {
    root: PathBuf,
    dir: PathBuf,
    env: Arc<dyn Environment>,
    owner: Arc<Authority>,
    readers: Arc<readers::Readers>,
    pins_changed: Box<dyn Fn() + Send + Sync>,
    records: Mutex<ValidatedJournal<Records>>,
    bindings: Mutex<super::OrchestratorStore>,
    archive: Mutex<archive::Archive>,
}
impl StrigoiStore {
    pub fn new(path: &Path) -> Self {
        Self::with_environment(path, Arc::new(System))
    }
    pub fn with_environment(path: &Path, env: Arc<dyn Environment>) -> Self {
        let root = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        let dir = root.join("orchestration/strigoi");
        let mut owners = OWNERS.lock();
        owners.retain(|_, v| v.strong_count() != 0);
        let key = canonical(&root);
        let slot = owners.entry(key.clone()).or_default();
        let owner = slot.upgrade().unwrap_or_else(|| {
            Arc::new(Authority {
                serial: super::OrchestratorStore::canonical_authority(key),
                ..Default::default()
            })
        });
        *slot = Arc::downgrade(&owner);
        Self {
            env,
            readers: owner
                .readers
                .get_or_init(|| Arc::new(readers::Readers::new(&root)))
                .clone(),
            owner,
            pins_changed: Box::new(|| {}),
            records: Mutex::new(ValidatedJournal::new(dir.join("records.jsonl"), Records)),
            bindings: Mutex::new(super::OrchestratorStore::new(&root)),
            archive: Mutex::new(archive::Archive::new(&dir)),
            dir,
            root,
        }
    }
    /// Retention is derived from the catalog plus resident and source pins.
    /// Registry writers install this hook; direct store users have no such cache.
    pub fn on_pins_changed(mut self, notify: impl Fn() + Send + Sync + 'static) -> Self {
        self.pins_changed = Box::new(notify);
        self
    }
    pub fn with_authority<T>(&self, apply: impl FnOnce() -> T) -> T {
        let _guard = self.owner.serial.lock();
        apply()
    }
    fn snapshot<T>(
        &self,
        select: impl FnOnce(&Resident) -> T,
    ) -> Result<(T, super::JournalSnapshot)> {
        let ((active, value), token) = self
            .records
            .lock()
            .read_reconciled(|s| (s.state["activeBinding"].clone(), select(s)))
            .map_err(|e| {
                if e.code() == "STRIGOI_CORRUPT_STATE" {
                    e
                } else {
                    diagnostic(
                        "STRIGOI_CORRUPT_STATE",
                        "Resident journal unavailable or invalid",
                    )
                }
            })?;
        // R2 checks the current resident against the ordinary log on every
        // selection, even when the resident inode has not changed.
        let current = self
            .bindings
            .lock()
            .resident_state()
            .map_err(errors::ordinary)?;
        if current["activeBinding"] != active {
            return Err(StoreError::Changed("Resident changed during validation"));
        }
        Ok((value, token))
    }
    pub fn read(&self) -> Result<Value> {
        self.with_authority(|| Ok(self.snapshot(|s| s.state.clone())?.0))
    }
    pub fn pins(&self) -> Result<IndexSet<String>> {
        self.with_authority(|| Ok(self.snapshot(|s| s.pins.clone())?.0))
    }
    fn sync(&self, snapshot: &super::JournalSnapshot) -> Result<()> {
        {
            let log = self.records.lock();
            log.assert_current(snapshot)?;
            sync_records(log.path())
                .map_err(|_| diagnostic("STRIGOI_IO_ERROR", "Resident journal sync failed"))?;
            log.assert_current(snapshot)?;
        }
        // A visible receipt may be the result of a failed directory sync.
        // Confirming the retry is then the first durable publication.
        (self.pins_changed)();
        Ok(())
    }
    pub fn confirm_mutation(&self, id: &str) -> Result<()> {
        self.with_authority(|| {
            let (found, snapshot) = self.snapshot(|s| s.mutations.contains_key(id))?;
            if !found {
                return Err(diagnostic(
                    "STRIGOI_MUTATION_CONFLICT",
                    "Unknown resident mutation",
                ));
            }
            self.sync(&snapshot)
        })
    }
    /// Serialize only identical mutation IDs across handles for this root.
    /// Never wait for another capture while holding resident authority.
    pub(crate) fn checkpoint_gate(&self, id: &str) -> Arc<Mutex<()>> {
        let mut active = self.owner.checkpoints.lock();
        active.retain(|_, gate| gate.strong_count() > 0);
        let slot = active.entry(id.into()).or_default();
        let gate = slot.upgrade().unwrap_or_default();
        *slot = Arc::downgrade(&gate);
        gate
    }

    /// A client may have lost the reply after the append or the directory
    /// sync. Require the exact receipt from the original mutation, still
    /// referenced by current state. Never substitute a later latestPacket.
    pub(crate) fn checkpoint_receipt(&self, id: &str, hash: &str) -> Result<Option<Value>> {
        self.with_authority(|| {
            let (packet, snapshot) = self.snapshot(|s| -> Result<_> {
                let conflict =
                    || diagnostic("STRIGOI_MUTATION_CONFLICT", "STRIGOI_MUTATION_CONFLICT");
                let invalid = || diagnostic("STRIGOI_CORRUPT_STATE", "Invalid checkpoint receipt");
                let mut receipts = list(&s.state, "continuityReceipts")
                    .iter()
                    .filter(|r| r["mutationId"] == id);
                let current = receipts.next();
                let Some((_, original)) = s.mutations.get(id) else {
                    if current.is_some() {
                        return Err(invalid());
                    }
                    return Ok(None);
                };
                let mut prior = list(original, "continuityReceipts")
                    .iter()
                    .filter(|r| r["mutationId"] == id);
                let receipt = prior.next().ok_or_else(conflict)?;
                if receipt.get("adoption").is_some() || receipt["requestHash"] != hash {
                    return Err(conflict());
                }
                if prior.next().is_some()
                    || receipts.next().is_some()
                    || Some(receipt) != current
                    || original["latestPacket"] != receipt["packet"]
                {
                    return Err(invalid());
                }
                Ok(Some(receipt["packet"].clone()))
            })?;
            let packet = packet?;
            if packet.is_some() {
                self.sync(&snapshot)?;
            }
            Ok(packet)
        })
    }
    pub fn compare_and_swap(&self, expected: u64, id: &str, next: &Value) -> Result<Value> {
        self.with_authority(|| self.commit(expected, id, next))
    }
    fn commit(&self, expected: u64, id: &str, next: &Value) -> Result<Value> {
        // Parse through the R2 schema to reproduce Zod stripping and insertion
        // order before hashing. The hash and mutation ID are envelope fields.
        let mut envelope = jsjson::Document(
            json!({"revision":1,"mutationId":"pending","requestHash":"0".repeat(64)}),
        );
        envelope["state"] = jsjson::clone_value(next);
        let mut row = wire::parse("resident", &envelope)?;
        drop(envelope);
        let next = row["state"].take();
        validate(&next)?;
        if id.is_empty()
            || expected >= jsjson::MAX_SAFE_INTEGER
            || number(&next, "revision") != expected + 1
        {
            return Err(plain("Invalid Strigoi mutation"));
        }
        let digest = hash(&json!({"expected":expected,"next":next}))?;
        for _ in 0..3 {
            let ((state, prior, tail, new_pins), snapshot) = self.snapshot(|s| {
                (
                    s.state.clone(),
                    s.mutations.get(id).cloned(),
                    s.tail.clone(),
                    referenced(&next)
                        .filter(|k| !s.pins.contains(*k))
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
            })?;
            if let Some((previous, state)) = prior {
                if previous != digest {
                    return Err(diagnostic(
                        "STRIGOI_MUTATION_CONFLICT",
                        "Resident mutation ID reused",
                    ));
                }
                self.sync(&snapshot)?;
                return Ok(state);
            }
            if number(&state, "revision") != expected {
                return Err(diagnostic(
                    "STRIGOI_REVISION_CONFLICT",
                    "Resident revision changed",
                ));
            }
            self.assert_retainable(&new_pins)?;
            advance(&state, &next)?;
            if let Some(session) = next["activeBinding"]["sessionId"].as_str()
                && self
                    .bindings
                    .lock()
                    .find_by_session_id(session)
                    .map_err(errors::ordinary)?
                    .is_some_and(|b| b["kind"] != "resident")
            {
                return Err(diagnostic(
                    "STRIGOI_SESSION_CONFLICT",
                    "Resident session conflicts with ordinary binding",
                ));
            }
            let mut log = self.records.lock();
            let result = (|| -> Result<()> {
                let gate = super::OrchestratorStore::snapshot_gate(&self.root)?;
                let _hold = gate.lock();
                if !tail.is_empty() {
                    let path = self
                        .dir
                        .join(format!("records.jsonl.tail-{}", self.env.uuid()));
                    let evidence = json!({"encoding":"base64","bytes":STANDARD.encode(&tail)});
                    files::write_atomic_private_file(&path, wire::line(&evidence)?)?;
                    return log.repair_tail(&snapshot);
                }
                let record = json!({
                    "revision": expected + 1,
                    "mutationId": id,
                    "requestHash": digest,
                    "state": next
                });
                log.append(&record, Some(&snapshot))?;
                sync_records(log.path())
            })();
            match result {
                Ok(()) if tail.is_empty() => {
                    drop(log);
                    if !new_pins.is_empty() || references(&state).ne(references(&next)) {
                        (self.pins_changed)();
                    }
                    return Ok(next);
                }
                Ok(()) | Err(StoreError::Changed(_)) => continue,
                Err(_) => {
                    return Err(diagnostic(
                        "STRIGOI_IO_ERROR",
                        "Resident journal write or sync failed",
                    ));
                }
            }
        }
        Err(diagnostic(
            "STRIGOI_IO_ERROR",
            "Resident journal kept changing during mutation",
        ))
    }
}
