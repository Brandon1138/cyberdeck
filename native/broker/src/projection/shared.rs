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

pub(crate) struct Shared {
    pub ctx: Arc<ReadContext>,
    pub started: i64,
    pub bindings: Mutex<OrchestratorStore>,
    // RPC invalidations are independent of session updates and telemetry.
    pub fleet_invalidate: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    pub transcript: Mutex<ThreadTranscriptStore>,
    pub(super) runtime: std::sync::OnceLock<Mutex<indexmap::IndexMap<String, Arc<Value>>>>,
    config: Mutex<Option<Arc<Document>>>,
    catalog: Mutex<Option<Arc<Catalog>>>,
    replay: Mutex<Option<Replay>>,
    pub(crate) publication: std::sync::OnceLock<Publication>,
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
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Generation {
    pub catalog: [u64; 2],
    pub replay: u64,
}

impl Shared {
    pub fn new(ctx: Arc<ReadContext>) -> Arc<Self> {
        Arc::new(Self {
            started: now_ms(),
            runtime: Default::default(),
            bindings: Mutex::new(OrchestratorStore::new(&ctx.state_dir)),
            fleet_invalidate: Default::default(),
            transcript: Mutex::new(ThreadTranscriptStore::new(&ctx.state_dir)),
            ctx,
            config: Mutex::default(),
            catalog: Mutex::default(),
            replay: Mutex::default(),
            publication: Default::default(),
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
            }
            Cache::Catalog => {
                // A delete may retire segments or remove the completion ledger.
                if self.runtime.get().is_none() {
                    *self.transcript.lock() = ThreadTranscriptStore::new(&self.ctx.state_dir);
                }
                *self.catalog.lock() = None;
            }
            // Retain validated progress privately. No caller can use the
            // previous fold again without verifying its prefix first.
            Cache::Replay => {}
        }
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
        let (mut records, expired) = self.catalog_records()?;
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
                records,
                expired,
                legacy: Arc::new(legacy),
            }))
            .clone())
    }

    pub(super) fn with_replay<T>(&self, read: impl FnOnce(&mut History) -> Result<T>) -> Result<T> {
        let fence = self.publication.get().map(|p| p.reader(self)).transpose()?;
        let mut cache = self.replay.lock();
        let generation = self.generation(Cache::Replay);
        if cache.as_ref().is_none_or(|r| r.generation != generation) {
            let prior = cache.take().map(|r| r.history);
            let history =
                Publication::refresh(self, || History::refresh(&self.ctx.state_dir, prior))?;
            *cache = Some(Replay {
                history,
                generation,
            });
        }
        drop(fence);
        let history = &mut cache.as_mut().expect("initialized above").history;
        // Only the sessions closure may add synthetic legacy registrations.
        // Never allow them to escape into agents or the next durable suffix.
        let durable = history.state.subjects.len();
        let result = read(history);
        history.state.subjects.truncate(durable);
        history.state.audits.clear();
        result
    }

    pub(super) fn events<T>(&self, read: impl FnOnce(&History) -> Result<T>) -> Result<T> {
        self.with_replay(|h| read(h))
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
mod invalidation {
    use super::*;
    use crate::projection::{agents::Agents, sessions::Sessions};
    use serde_json::json;
    use std::{fs, io::Write, path::Path};
    use tempfile::TempDir;

    const ACTOR: &str = "00000000-0000-4000-8000-000000000003";
    const WORKER: &str = "00000000-0000-4000-8000-000000000001";
    const JOURNAL: &str = "orchestration/worker-coordination-v1.jsonl";
    const CATALOG: &str = "sessions/catalog.jsonl";

    fn row(path: &str, n: usize) -> Value {
        let seed = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/store/ts");
        let bytes = fs::read(seed.join(path)).unwrap();
        jsjson::parse_slice(bytes.split(|b| *b == b'\n').nth(n).unwrap()).unwrap()
    }
    fn append(root: &Path, path: &str, row: &Value) {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .unwrap();
        writeln!(f, "{}", jsjson::stringify(row).unwrap()).unwrap();
        f.sync_all().unwrap();
    }
    fn seed() -> (TempDir, Arc<Shared>, Sessions, Agents) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bindings = "orchestration/bindings.jsonl";
        append(root, bindings, &row(bindings, 0));
        append(root, CATALOG, &row(CATALOG, 3));
        append(root, JOURNAL, &row(JOURNAL, 0));
        fs::write(
            root.join("config.json"),
            r#"{"threadRetention":{"maxAgeDays":null}}"#,
        )
        .unwrap();
        let shared = Shared::new(Arc::new(ReadContext {
            state_dir: root.to_owned(),
        }));
        let sessions = Sessions::from_shared(shared.clone()).unwrap();
        let agents = Agents::new(shared.clone());
        (dir, shared, sessions, agents)
    }
    fn params() -> Value {
        json!({"actorSessionId":ACTOR,"view":"all","limit":50})
    }

    #[test]
    fn sessions_catalog_retention_truth_and_fleet_follow_commits() {
        let (dir, shared, sessions, agents) = seed();
        let old = sessions.record(WORKER).unwrap();
        let mut retained = None;
        let before = sessions.fleet_snapshot(None, &mut retained).unwrap();
        assert_eq!(
            before["snapshot"]["threads"][0]["workerTruth"]["state"],
            "interrupted"
        );
        assert_eq!(
            agents.events(&params()).unwrap()["state"][0]["truth"]["state"],
            "interrupted"
        );
        let _ = sessions.execution_health().unwrap();
        let audit = || {
            sessions.activity(Some((WORKER, false, 0, 1))).unwrap()["events"][0]["sourceKey"]
                .clone()
        };
        let key = audit();
        assert!(key.is_string());
        let mut changed = row(CATALOG, 3);
        changed["eventId"] = uuid::Uuid::new_v4().to_string().into();
        changed["snapshot"]["name"] = "second".into();
        changed["snapshot"]["executionState"] = "failed".into();
        changed["snapshot"]["exitCode"] = 1.into();
        changed["snapshot"]["updatedAt"] = "2001-01-01T00:00:00Z".into();
        append(dir.path(), CATALOG, &changed);
        shared.invalidate(Cache::Catalog);
        assert_eq!(key, audit());
        assert!(old.get("name").is_none());
        assert_eq!(sessions.record(WORKER).unwrap()["name"], "second");
        assert_eq!(sessions.list()[0]["name"], "second");
        assert_eq!(
            sessions.local_snapshot(0).unwrap()["workers"][0]["lifecycle"]["state"],
            "failed"
        );
        let next = sessions
            .fleet_snapshot(before["version"].as_str(), &mut retained)
            .unwrap();
        assert_ne!(before["version"], next["version"]);
        assert_eq!(
            next["snapshot"]["threads"][0]["workerTruth"]["state"],
            "failed"
        );
        assert_eq!(
            agents.events(&params()).unwrap()["state"][0]["truth"]["state"],
            "failed"
        );
        let inbox = agents.notifications(&params()).unwrap();
        assert!(
            inbox["notifications"][0]["summary"]
                .as_str()
                .unwrap()
                .starts_with("second:")
        );
        fs::write(dir.path().join("config.json"),r#"{"threadRetention":{"maxAgeDays":1},"containerRuntime":{"slots":7},"budget":{"maxJobs":9}}"#).unwrap();
        shared.invalidate(Cache::Config);
        assert_eq!(sessions.list(), json!([]));
        assert!(sessions.record(WORKER).is_none());
        assert_eq!(sessions.execution_health().unwrap()["slots"]["capacity"], 7);
        assert_eq!(sessions.worker_coordination().unwrap(), json!([]));
        assert_eq!(sessions.activity(None).unwrap()["retained"], 0);
        assert_eq!(
            agents.budget(&params()).unwrap()["declaration"]["maxJobs"],
            9
        );
        assert_eq!(agents.events(&params()).unwrap()["state"], json!([]));
        assert_eq!(agents.notifications(&params()).unwrap()["pending"], 0);
    }

    #[test]
    fn agents_and_activity_share_replay_after_both_have_read() {
        let (dir, shared, sessions, agents) = seed();
        let p = params();
        let mut retained = None;
        let before = sessions.fleet_snapshot(None, &mut retained).unwrap();
        let prior = sessions.activity(None).unwrap();
        assert_eq!(agents.events(&p).unwrap()["returned"], 0);
        assert_eq!(agents.notifications(&p).unwrap()["pending"], 1);
        let mut update = row(JOURNAL, 1);
        update["subjects"][0]["lease"]["state"] = "orphaned".into();
        update["subjects"][0]["lease"]["controller"]["controllerId"] = "another".into();
        append(dir.path(), JOURNAL, &update);
        shared.invalidate(Cache::Replay);
        let page = agents.events(&p).unwrap();
        assert_eq!(page["returned"], 5);
        assert_eq!(page["state"].as_array().unwrap().len(), 1);
        assert_eq!(page["state"][0]["leaseState"], "orphaned");
        assert_eq!(page["state"][0]["lastOrdinal"], 5);
        assert_eq!(agents.notifications(&p).unwrap()["pending"], 0);
        assert_eq!(sessions.worker_coordination().unwrap()[0]["orphaned"], true);
        let next = sessions
            .fleet_snapshot(before["version"].as_str(), &mut retained)
            .unwrap();
        assert_eq!(
            next["snapshot"]["threads"][0]["coordination"]["orphaned"],
            true
        );
        assert!(
            sessions.activity(None).unwrap()["retained"]
                .as_u64()
                .unwrap()
                > prior["retained"].as_u64().unwrap()
        );
        append(dir.path(), JOURNAL, &update);
        shared.invalidate(Cache::Replay);
        assert_eq!(
            agents.events(&p).unwrap_err().code,
            "DUPLICATE_TRANSACTION_ID"
        );
        let error = sessions.activity(None).unwrap_err();
        assert_eq!(error.code(), "DUPLICATE_TRANSACTION_ID");
        assert_eq!(error.line(), Some(3));
        fs::write(dir.path().join(JOURNAL), "").unwrap();
        shared.invalidate(Cache::Replay);
        assert_eq!(agents.events(&p).unwrap()["returned"], 0);
        assert_eq!(
            sessions.activity(None).unwrap()["retained"],
            prior["retained"]
        );
    }
}
