//! One immutable source snapshot per registry. The two projections retain
//! their own policy, Scout recovery, lease views and request-local cursors.
use super::{
    context::ReadContext,
    sessions::{self, history::History},
};
use crate::{
    jsjson::{self, Document, Js},
    store::{OrchestratorStore, Result, SessionStore, ThreadTranscriptStore},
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

pub(crate) struct Shared {
    pub ctx: Arc<ReadContext>,
    pub started: i64,
    pub bindings: Mutex<OrchestratorStore>,
    pub transcript: Mutex<ThreadTranscriptStore>,
    config: Mutex<Option<Arc<Document>>>,
    catalog: Mutex<Option<Arc<Catalog>>>,
    replay: Mutex<Option<Replay>>,
    generations: [AtomicU64; 3],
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
}

pub(super) struct Catalog {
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
    history: History,
    // Fleet may append synthetic registrations to the activity history.
    // Agents run their own lease projection over the durable prefix only.
    durable_subjects: usize,
    agents_done: bool,
    activity_done: bool,
}

impl Shared {
    pub fn new(ctx: Arc<ReadContext>) -> Arc<Self> {
        Arc::new(Self {
            started: now_ms(),
            bindings: Mutex::new(OrchestratorStore::new(&ctx.state_dir)),
            transcript: Mutex::new(ThreadTranscriptStore::new(&ctx.state_dir)),
            ctx,
            config: Mutex::default(),
            catalog: Mutex::default(),
            replay: Mutex::default(),
            generations: Default::default(),
        })
    }

    #[allow(dead_code)] // Phase 2 tracks wire the writers.
    /// Drop the cached source snapshot and bump its generation. See [`Cache`].
    pub(crate) fn invalidate(&self, cache: Cache) {
        match cache {
            Cache::Config => *self.config.lock() = None,
            Cache::Catalog => *self.catalog.lock() = None,
            Cache::Replay => *self.replay.lock() = None,
        }
        self.generations[cache as usize].fetch_add(1, Ordering::AcqRel);
    }

    #[allow(dead_code)] // Phase 2 tracks wire the derived caches.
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
        let records = SessionStore::new(&self.ctx.state_dir).load()?;
        let expired = sessions::registry::expired(
            &records,
            &self.config()?["threadRetention"],
            self.started,
        )?;
        let legacy = records
            .iter()
            .filter(|r| r["kind"] != "orchestrator")
            .map(sessions::coordination::legacy_record)
            .collect();
        let at = iso(self.started);
        let records = records
            .into_iter()
            .map(|mut row| {
                sessions::registry::recover(&mut row, &at);
                Arc::new(row)
            })
            .collect();
        Ok(cache
            .insert(Arc::new(Catalog {
                records,
                expired,
                legacy: Arc::new(legacy),
            }))
            .clone())
    }

    fn with_replay<T>(&self, read: impl FnOnce(&mut Replay) -> Result<T>) -> Result<T> {
        let mut cache = self.replay.lock();
        if cache.is_none() {
            let history = History::open(&self.ctx.state_dir)?;
            *cache = Some(Replay {
                durable_subjects: history.state.subjects.len(),
                history,
                agents_done: false,
                activity_done: false,
            });
        }
        let replay = cache.as_mut().expect("initialized above");
        let value = read(replay)?;
        // Both consumers publish their own cache before releasing their
        // initialization lock. No later request needs the SQLite spill.
        if replay.agents_done && replay.activity_done {
            *cache = None;
        }
        Ok(value)
    }

    pub(super) fn fleet<T>(&self, read: impl FnOnce(&mut History) -> Result<T>) -> Result<T> {
        self.with_replay(|r| read(&mut r.history))
    }

    pub(super) fn activity<T>(&self, read: impl FnOnce(&History) -> Result<T>) -> Result<T> {
        self.with_replay(|r| {
            let value = read(&r.history)?;
            r.history.state.audits = Vec::new();
            r.activity_done = true;
            Ok(value)
        })
    }

    pub(super) fn events<T>(&self, read: impl FnOnce(&History, usize) -> Result<T>) -> Result<T> {
        self.with_replay(|r| {
            let value = read(&r.history, r.durable_subjects)?;
            r.history.state.checkpoints = Vec::new();
            r.agents_done = true;
            Ok(value)
        })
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
