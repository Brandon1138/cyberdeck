//! One validated source snapshot per generation and registry. The two projections retain
//! their own policy, Scout recovery, lease views and request-local cursors.
use super::{
    context::ReadContext,
    sessions::{self, history::History},
};
use crate::{
    jsjson::{self, Document, Js},
    store::{OrchestratorStore, Result, ThreadTranscriptStore, coordination_write::Publication},
};
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use time::OffsetDateTime;

type Observation = dyn Fn(&str, &Value) -> Option<(Value, Value)> + Send + Sync;

/// A durable row can outlive a sample or race the installation of a runtime.
/// Only an explicit lifecycle transition is evidence of an exit.
pub(super) fn unobserved_process(row: &Value, out: &mut Value) -> bool {
    let (state, detail) = match row["executionState"].as_str() {
        Some("starting" | "active") if !row["exitCode"].is_null() => return false,
        Some("starting" | "active") if row["attentionState"] == "stopping" => (
            "stopping",
            "Stop requested; waiting for the provider process to exit",
        ),
        Some("starting") => ("starting", "Provider process launching"),
        Some("active") => ("unknown", "Current provider activity is unavailable"),
        Some("errored") => ("errored", "Provider session took an unrecoverable fault"),
        _ => return false,
    };
    out["state"] = state.into();
    out["terminal"] = (state == "errored").into();
    out["detail"] = detail.into();
    true
}

pub(crate) struct Shared {
    pub ctx: Arc<ReadContext>,
    pub started: i64,
    pub bindings: Mutex<OrchestratorStore>,
    // RPC invalidations are independent of session updates and telemetry.
    pub fleet_invalidate: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    // Both projections use the same generation- and PID-fenced observer. Only
    // the writable runtime installs it, with a weak reference to its owner.
    pub(crate) observe: std::sync::OnceLock<Box<Observation>>,
    pub transcript: Mutex<ThreadTranscriptStore>,
    pub(super) runtime: std::sync::OnceLock<Mutex<indexmap::IndexMap<String, Arc<Value>>>>,
    pub(super) active_workers: AtomicU64,
    config: Mutex<Option<Arc<Document>>>,
    catalog: Mutex<Option<Arc<Catalog>>>,
    replay: Mutex<Option<Replay>>,
    pub(crate) publication: std::sync::OnceLock<Publication>,
    /// The one coordination writer session for this state root. Startup
    /// migration, liveness observation and lease methods share its validated
    /// replay and checkpoint policy instead of each re-parsing the journal.
    pub(crate) coordination: crate::store::coordination_write::Writer,
    generations: [AtomicU64; 4],
}

/// Phase 2 write seam. A method that durably changed a store calls
/// [`Shared::invalidate`] after the commit (never before, never instead of the
/// fsync) so the next read re-projects from disk. Writers never patch cached
/// projections in place. Derived caches in either method family compare
/// [`Shared::generation`] with the value they were built at and rebuild on change.
#[allow(dead_code)] // Phase 2 tracks wire the writers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cache {
    /// config.json
    Config = 0,
    /// sessions catalog (sessions.jsonl and anything folded with it)
    Catalog = 1,
    /// worker coordination journal replay (subjects, events, leases, receipts)
    Replay = 2,
    /// Activity pages and pins do not change coordination authority.
    Activity = 3,
}

pub(super) struct Catalog {
    pub generation: [u64; 2],
    pub config: Arc<Document>,
    pub records: Vec<Arc<Value>>,
    pub expired: HashSet<String>,
    // Migration sees the original lifecycle, even for recovered processes.
    legacy: Arc<Vec<Value>>,
}

impl Catalog {
    pub fn legacy(&self, retained: impl Fn(&str) -> bool) -> Arc<Vec<Value>> {
        if self.expired.is_empty() {
            return self.legacy.clone();
        }
        Arc::new(
            self.legacy
                .iter()
                .filter(|r| retained(sessions::text(&r["id"])))
                .cloned()
                .collect(),
        )
    }
}

struct Replay {
    history: Arc<Mutex<History>>,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Generation {
    pub catalog: [u64; 2],
    pub replay: u64,
}

impl Shared {
    pub fn new(ctx: Arc<ReadContext>) -> Arc<Self> {
        Self::at(ctx, now_ms())
    }

    pub(crate) fn at(ctx: Arc<ReadContext>, started: i64) -> Arc<Self> {
        Arc::new(Self {
            started,
            runtime: Default::default(),
            active_workers: AtomicU64::default(),
            bindings: Mutex::new(OrchestratorStore::new(&ctx.state_dir)),
            fleet_invalidate: Default::default(),
            observe: Default::default(),
            transcript: Mutex::new(ThreadTranscriptStore::new(&ctx.state_dir)),
            ctx,
            config: Mutex::default(),
            catalog: Mutex::default(),
            replay: Mutex::default(),
            publication: Default::default(),
            coordination: Default::default(),
            generations: Default::default(),
        })
    }

    #[allow(dead_code)] // Phase 2 tracks wire the writers.
    /// Drop the cached source snapshot and bump its generation. See [`Cache`].
    pub(crate) fn invalidate(&self, cache: Cache) {
        match cache {
            Cache::Config => {
                // catalog() folds expiration using config, in this lock order.
                let mut catalog = self.catalog.lock();
                *self.config.lock() = None;
                *catalog = None;
                self.bump(cache);
            }
            Cache::Catalog => {
                // A delete may retire segments or remove the completion ledger.
                if self.runtime.get().is_none() {
                    *self.transcript.lock() = ThreadTranscriptStore::new(&self.ctx.state_dir);
                }
                let mut catalog = self.catalog.lock();
                *catalog = None;
                self.bump(cache);
            }
            // Retain validated progress privately. No caller can use the
            // previous fold again without verifying its prefix first.
            Cache::Replay | Cache::Activity => self.bump(cache),
        }
    }

    fn bump(&self, cache: Cache) {
        self.generations[cache as usize].fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn generations(&self) -> Generation {
        Generation {
            catalog: [
                self.generation(Cache::Config),
                self.generation(Cache::Catalog),
            ],
            replay: self.generation(Cache::Replay),
        }
    }

    /// Monotonic counter of committed writes that invalidated `cache`.
    pub(crate) fn generation(&self, cache: Cache) -> u64 {
        self.generations[cache as usize].load(Ordering::Acquire)
    }

    pub fn config(&self) -> Result<Arc<Document>> {
        let mut cache = self.config.lock();
        if let Some(value) = &*cache {
            return Ok(value.clone());
        }
        let config = sessions::optional_json(&self.ctx.state_dir.join("config.json"))?;
        Ok(cache.insert(Arc::new(config)).clone())
    }

    pub(super) fn catalog(&self) -> Result<Arc<Catalog>> {
        let mut cache = self.catalog.lock();
        if let Some(value) = &*cache {
            return Ok(value.clone());
        }
        // Invalidation takes this same lock. Pin the config and membership
        // together, then let expensive derivation finish over these Arcs even
        // if a newer catalog is published in the meantime.
        let config = self.config()?;
        let (mut records, expired) = self.catalog_records(&config)?;
        let legacy = records
            .iter()
            .filter(|r| r["kind"] != "orchestrator")
            .map(|r| sessions::coordination::legacy_record(r))
            .collect();
        if self.runtime.get().is_none() {
            let at = iso(self.started);
            for row in &mut records {
                sessions::registry::recover(Arc::make_mut(row), &at);
            }
        }
        Ok(cache
            .insert(Arc::new(Catalog {
                generation: self.generations().catalog,
                config,
                records,
                expired,
                legacy: Arc::new(legacy),
            }))
            .clone())
    }

    /// Called once inside the startup writer's publication fence. The
    /// reader and activity backfill see the very same validated transaction
    /// order, including the result of any checkpoint re-selection.
    pub(crate) fn seed_replay(&self, history: History) -> Arc<Mutex<History>> {
        let history = Arc::new(Mutex::new(history));
        *self.replay.lock() = Some(Replay {
            history: history.clone(),
            generation: self.generation(Cache::Replay),
        });
        history
    }

    // Under the publication fence, advance only a private unpinned reader.
    // A concurrent read, partial fold or cache gap forces fresh SQL replay.
    pub(crate) fn sql_replay_commit(&self, row: &Value) {
        let previous = self.generation(Cache::Replay);
        self.invalidate(Cache::Replay);
        if let Some(mut slot) = self.replay.try_lock()
            && let Some(cache) = slot.as_mut()
            && cache.generation == previous
            && let Some(history) = Arc::get_mut(&mut cache.history)
        {
            if history.get_mut().startup_row(row).is_ok() {
                cache.generation = previous.wrapping_add(1);
            } else {
                *slot = None;
            }
        }
    }

    pub(super) fn with_replay<T>(
        &self,
        read: impl FnOnce(&mut History, u64) -> Result<T>,
    ) -> Result<T> {
        let fence = self.publication.get().map(|p| p.reader(self)).transpose()?;
        let mut cache = self.replay.lock();
        let generation = self.generation(Cache::Replay);
        if cache.as_ref().is_none_or(|r| r.generation != generation) {
            // The startup activity reader may still pin the old snapshot.
            // Never mutate it underneath reconciliation.
            let prior = cache
                .take()
                .and_then(|r| Arc::into_inner(r.history))
                .map(Mutex::into_inner);
            let history =
                Publication::refresh(self, || History::refresh(&self.ctx.state_dir, prior))?;
            *cache = Some(Replay {
                history: Arc::new(Mutex::new(history)),
                generation,
            });
        }
        drop(fence);
        let mut history = cache.as_ref().expect("initialized above").history.lock();
        // Only the sessions closure may add synthetic legacy registrations.
        // Never allow them to escape into agents or the next durable suffix.
        let durable = history.state.subjects.len();
        let result = read(&mut history, generation);
        history.state.subjects.truncate(durable);
        history.state.audits.clear();
        result
    }

    pub(super) fn events<T>(&self, read: impl FnOnce(&History) -> Result<T>) -> Result<T> {
        self.with_replay(|h, _| read(h))
    }
}

// JSON.stringify(value, null, 2) adds a space after each property colon
// and indented newlines around each nonempty container. Count those bytes
// without constructing a potentially quadratic indented document.
pub(super) fn report_fits(report: &Value, limit: usize) -> bool {
    let Ok(bytes) = crate::jsjson::stringify(report) else {
        return false;
    };
    let mut size = bytes.len() + 1; // trailing LF
    let mut stack = vec![(report, 0usize)];
    while let Some((v, depth)) = stack.pop() {
        let n = match v {
            Value::Object(o) => {
                size += o.len();
                stack.extend(o.values().map(|x| (x, depth + 1)));
                o.len()
            }
            Value::Array(a) => {
                stack.extend(a.iter().map(|x| (x, depth + 1)));
                a.len()
            }
            _ => 0,
        };
        if n != 0 {
            size += n * (3 + 2 * depth) + 1 + 2 * depth;
        }
        if size > limit {
            return false;
        }
    }
    true
}

pub(super) fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}
pub(super) fn iso(ms: i64) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|v| v.format(fmt).ok())
        .unwrap_or_default()
}
// Zod validates the calendar and requires UTC with seconds. Date.parse
// alone also accepts e.g. February 30 and 24:00.
pub(super) fn valid_datetime(raw: &str) -> bool {
    let b = raw.as_bytes();
    if b.len() < 20 || b[10] != b'T' || b[16] != b':' || !raw.ends_with('Z') {
        return false;
    }
    jsjson::date_parse_ms(raw)
        .and_then(|ms| OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).ok())
        .is_some_and(|at| at.day() == (b[8] - b'0') * 10 + (b[9] - b'0'))
}

// These digests cover JSON bytes, not the in-memory marker representation.
// Borrow untrusted fields so extra nested data cannot cause recursive clones.
pub(super) fn source_digest(row: &Value, part: bool) -> Result<String> {
    let fields = ["kind", "id", "revision", "sha256", "part"].map(|k| Js(&row[k]));
    let len = if part { 5 } else { 4 };
    let key = &fields[..len];
    Ok(hex::encode(Sha256::digest(jsjson::to_vec(&key)?)))
}

pub(super) fn archive_digest(previous: &str, sources: &Value) -> Result<String> {
    #[derive(serde::Serialize)]
    struct Proof<'a> {
        previous: &'a str,
        sources: Js<'a>,
    }
    let bytes = jsjson::to_vec(&Proof {
        previous,
        sources: Js(sources),
    })?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_size_includes_js_escapes_indentation_and_lf() {
        let v = jsjson::parse(r#"{"a":[1.0,"\ud800"],"b":{}}"#).unwrap();
        let size = r#"{
  "a": [
    1,
    "\ud800"
  ],
  "b": {}
}
"#
        .len();
        assert!(report_fits(&v, size));
        assert!(!report_fits(&v, size - 1));
    }

    #[test]
    fn durable_datetimes_are_stricter_than_observation_times() {
        assert!(valid_datetime("2024-02-29T01:02:03.456Z"));
        for stamp in [
            "2026-02-29T00:00:00Z",
            "2026-03-01T24:00:00Z",
            "2026-03-01T12:34Z",
            "2026-03-01T01:02:03+01:00",
        ] {
            assert!(jsjson::date_parse_ms(stamp).is_some());
            assert!(!valid_datetime(stamp));
        }
    }
}

#[cfg(test)]
mod invalidation;
