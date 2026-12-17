//! The startup lock owns this journal. Serialize validation, write, sync and
//! publication; an uncertain append poisons all subsequent writes until reopen.
use super::*;
use std::io::Write;
use std::time::Instant;
use tokio::sync::Notify;

pub trait ActivitySink: Send + Sync {
    fn append(&self, event: Value) -> Task<'_>;
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sweep {
    Timeout,
    Cleanup,
}
#[derive(Default)]
struct Index {
    records: IndexMap<String, Arc<Value>>,
    deadlines: [IndexMap<String, i64>; 2],
    retry: IndexMap<String, Instant>,
}
fn ordered(v: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&k| v.get(k).map(|val| (k.into(), val.clone())))
            .collect(),
    )
}
fn row(v: &Value) -> Value {
    let mut r = ordered(
        v,
        &[
            "schemaVersion",
            "ref",
            "request",
            "phase",
            "updatedAt",
            "failure",
            "cleanupFailed",
            "cleanupEligibleAt",
            "attemptDeadline",
            "renewedLeaseExpiresAt",
            "guestOutcome",
            "manifestRef",
        ],
    );
    r["ref"] = ordered(
        &v["ref"],
        &[
            "brokerId",
            "executionId",
            "workerId",
            "sessionId",
            "generation",
            "executor",
            "workspaceId",
            "backendId",
        ],
    );
    r["request"] = ordered(&v["request"], &["executor", "profile"]);
    if let Some(g) = v.get("guestOutcome") {
        r["guestOutcome"] = ordered(g, &["exitCode", "oomKilled"])
    }
    r
}
fn date(v: &Value) -> Option<i64> {
    jsjson::date_parse_ms(v.as_str()?)
}
impl Index {
    fn project(&mut self, record: Arc<Value>) {
        let id = text(&record["ref"]["sessionId"]);
        if record["ref"]["executor"] == CONTAINER {
            let failed = record["phase"] == "failed";
            let retry = record["failure"] == "timeout"
                && (record["phase"] == "stopping" || failed && record["cleanupFailed"] == true);
            let timeout =
                date(&record["attemptDeadline"]).filter(|_| record["phase"] == "running" || retry);
            let cleanup = if failed {
                date(&record["cleanupEligibleAt"])
                    .or_else(|| date(&record["updatedAt"]).map(|n| n + 86_400_000))
            } else {
                None
            };
            self.retry.shift_remove(id);
            for (index, d) in self.deadlines.iter_mut().zip([timeout, cleanup]) {
                if let Some(at) = d {
                    index.insert(id.into(), at);
                } else {
                    index.shift_remove(id);
                }
            }
        }
        self.records.insert(id.into(), record);
    }
    fn eligible(&self, kind: Sweep, id: &str, at: i64, wall: i64) -> i64 {
        if kind == Sweep::Timeout
            && let Some(until) = self.retry.get(id)
            && let Some(left) = until.checked_duration_since(Instant::now())
        {
            return at.max(wall + left.as_nanos().div_ceil(1_000_000) as i64);
        }
        at
    }
}
pub struct ExecutionStore {
    pub broker_id: String,
    path: PathBuf,
    index: Mutex<Index>,
    writer: Arc<tokio::sync::Mutex<bool>>,
    pub(super) changes: [Notify; 2],
    activity: Option<Arc<dyn ActivitySink>>,
    pub(super) health: LiveHealth,
}
impl ExecutionStore {
    pub async fn open(
        root: PathBuf,
        health: LiveHealth,
        activity: Option<Arc<dyn ActivitySink>>,
    ) -> Result<Arc<Self>> {
        blocking(move || {
            let broker_id = crate::store::execution_id::open(&root).map_err(store_err)?;
            let path = root.join("worker-executions.jsonl");
            let mut index = Index::default();
            crate::store::complete_jsonl_lines(&path, |line, _| {
                if !line.is_empty() {
                    let doc = jsjson::document(line)?;
                    index.project(Arc::new(row(&doc)))
                }
                Ok(())
            })
            .map_err(store_err)?;
            Ok(Arc::new(Self {
                broker_id,
                path,
                index: Mutex::new(index),
                writer: Default::default(),
                changes: Default::default(),
                activity,
                health,
            }))
        })
        .await
    }
    pub fn get(&self, id: &str) -> Option<Arc<Value>> {
        self.index.lock().records.get(id).cloned()
    }
    pub fn list(&self) -> Vec<Arc<Value>> {
        self.index.lock().records.values().cloned().collect()
    }
    pub fn next_deadline(&self, kind: Sweep) -> Option<i64> {
        let index = self.index.lock();
        let wall = now();
        index.deadlines[kind as usize]
            .iter()
            .map(|(id, &at)| index.eligible(kind, id, at, wall))
            .min()
    }
    pub(super) fn due(&self, kind: Sweep, when: Option<i64>) -> Vec<Arc<Value>> {
        let index = self.index.lock();
        let wall = when.unwrap_or_else(now);
        index.deadlines[kind as usize]
            .iter()
            .filter(|(id, at)| index.eligible(kind, id, **at, wall) <= wall)
            .map(|(id, _)| index.records[id].clone())
            .collect()
    }
    pub(super) fn still_due(&self, kind: Sweep, candidate: &Arc<Value>, when: Option<i64>) -> bool {
        let index = self.index.lock();
        let id = text(&candidate["ref"]["sessionId"]);
        let wall = when.unwrap_or_else(now);
        index
            .records
            .get(id)
            .is_some_and(|r| Arc::ptr_eq(r, candidate))
            && index.deadlines[kind as usize]
                .get(id)
                .is_some_and(|&at| index.eligible(kind, id, at, wall) <= wall)
    }
    pub(super) fn defer(&self, candidate: &Value) {
        let id = text(&candidate["ref"]["sessionId"]);
        let mut i = self.index.lock();
        if i.deadlines[0].contains_key(id)
            && i.records
                .get(id)
                .is_some_and(|r| same_attempt(r, candidate))
        {
            i.retry
                .insert(id.into(), Instant::now() + Duration::from_secs(1));
        }
    }
    pub(super) async fn put(self: &Arc<Self>, v: &Value) -> Result<()> {
        self.replace(v, None).await
    }
    pub(super) async fn replace(
        self: &Arc<Self>,
        v: &Value,
        expected: Option<Arc<Value>>,
    ) -> Result<()> {
        let record = Arc::new(row(v));
        let store = self.clone();
        let mut poison = self.writer.clone().lock_owned().await;
        if *poison {
            return Err(err("EXECUTION_STORE_UNCERTAIN"));
        }
        let saved = blocking(move || {
            let r = &record["ref"];
            if r["brokerId"] != store.broker_id {
                return Err(err("EXECUTION_BROKER_MISMATCH"));
            }
            let prior = store.get(text(&r["sessionId"]));
            if expected.is_some_and(|e| prior.as_ref().is_none_or(|p| !Arc::ptr_eq(p, &e)))
                || r["executor"] != record["request"]["executor"]
                || prior.is_some_and(|p| {
                    ["executionId", "workerId", "executor"]
                        .iter()
                        .any(|k| p["ref"][*k] != r[*k])
                        || p["request"]["profile"] != record["request"]["profile"]
                        || p["ref"]["generation"].as_u64() > r["generation"].as_u64()
                })
            {
                return Err(err("EXECUTION_BINDING_CONFLICT"));
            }
            validate_ref(r)?;
            if record.get("renewedLeaseExpiresAt").is_some_and(|v| {
                // Match store::execution_id's UTC replay gate. Date.parse
                // alone accepts values that cannot be replayed on startup.
                let s = text(v);
                let b = s.as_bytes();
                b.len() < 20
                    || b[10] != b'T'
                    || b[16] != b':'
                    || b[17] >= b'6'
                    || !s.ends_with('Z')
                    || time::OffsetDateTime::parse(
                        s,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .is_err()
            }) {
                return Err(err("INVALID_REQUEST"));
            }
            let mut line = encode(&record)?;
            line.push('\n');
            let mut file = files::open_private_append_file(&store.path).map_err(store_err)?;
            *poison = true;
            file.write_all(line.as_bytes())?;
            files::sync_and_close(file).map_err(store_err)?;
            store.index.lock().project(record.clone());
            store.health.committed();
            if r["executor"] == CONTAINER {
                for n in &store.changes {
                    n.notify_one()
                }
            }
            *poison = false;
            Ok(record)
        })
        .await?;
        if let Some(activity) = &self.activity {
            let r = &saved["ref"];
            let key = format!(
                "execution:{}:{}:{}:{}",
                text(&r["executionId"]),
                r["generation"],
                text(&saved["phase"]),
                text(&saved["updatedAt"])
            );
            let _=activity.append(json!({"schemaVersion":1,"eventId":Uuid::new_v4(),"sourceKey":key,
                "runId":r["workerId"],"workerId":r["workerId"],"sessionId":r["sessionId"],"generation":r["generation"],"executionId":r["executionId"],
                "occurredAt":saved["updatedAt"],"observedAt":iso(now()),"kind":"execution.lifecycle","executionPhase":saved["phase"],"operation":"lifecycle",
                "outcome":if saved["phase"]=="failed"{"failed"}else{"observed"},"provenance":"broker","coverage":"complete-for-source"})).await;
        }
        Ok(())
    }
}
pub(super) fn validate_identity(r: &Value) -> Result<()> {
    if ["brokerId", "executionId", "workerId", "sessionId"]
        .iter()
        .any(|k| !valid_uuid(text(&r[*k])))
        || jsjson::js_number_to_index(&r["generation"]).unwrap_or(0) == 0
    {
        return Err(err("INVALID_REQUEST"));
    }
    Ok(())
}
pub(super) fn validate_ref(r: &Value) -> Result<()> {
    validate_identity(r)?;
    if text(&r["workspaceId"]).is_empty()
        || r.get("backendId").is_some_and(|v| text(v).is_empty())
        || !matches!(text(&r["executor"]), "host" | CONTAINER)
    {
        return Err(err("INVALID_REQUEST"));
    }
    Ok(())
}
pub(super) fn same_attempt(a: &Value, b: &Value) -> bool {
    ["executionId", "generation", "backendId"]
        .iter()
        .all(|k| a["ref"][*k] == b["ref"][*k])
        && a["attemptDeadline"] == b["attemptDeadline"]
}
