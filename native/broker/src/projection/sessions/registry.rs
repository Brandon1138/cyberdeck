use super::{Result, StoreError, millis, number, rows, text};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

fn retirement(r: &Value) -> &Value {
    r.get("meaningfulUpdatedAt").unwrap_or(&r["updatedAt"])
}

/// Select before rewriting live generations. A surviving descendant rescues
/// all its ancestors, even if the graph is malformed or has multiple parents.
pub(in crate::projection) fn expired(
    records: &[Value],
    policy: &Value,
    now: i64,
) -> Result<HashSet<String>> {
    let bad = StoreError::Invalid("Invalid thread retention policy");
    let days = match policy.get("maxAgeDays") {
        None => Some(7.0),
        Some(Value::Null) => None,
        Some(v) => Some(v.as_f64().filter(|n| *n > 0.0).ok_or(bad)?),
    };
    let max = match policy.get("maxThreads") {
        None => 200,
        Some(Value::Null) => usize::MAX,
        Some(v) if number(v) > 0 => number(v) as usize,
        _ => return Err(StoreError::Invalid("Invalid thread retention policy")),
    };
    let keep_pinned = policy["keepPinned"] != false;
    let mut candidates: Vec<_> = records
        .iter()
        .filter(|r| {
            !r["exitCode"].is_null()
                && matches!(
                    text(&r["executionState"]),
                    "exited" | "failed" | "cancelled"
                )
                && !(keep_pinned && r["pinned"] == true)
        })
        .collect();
    candidates
        .sort_by(|a, b| crate::jsjson::locale_compare(text(retirement(b)), text(retirement(a))));
    let mut expired = HashSet::new();
    for (i, r) in candidates.into_iter().enumerate() {
        if i >= max
            || days.is_some_and(|d| {
                millis(retirement(r)).is_some_and(|t| (t as f64) < now as f64 - d * 86_400_000.0)
            })
        {
            expired.insert(text(&r["id"]).to_owned());
        }
    }
    if expired.is_empty() {
        return Ok(expired);
    }
    let mut parents: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut live = vec![];
    for r in records.iter() {
        let id = text(&r["id"]);
        if expired.contains(id) {
            for child in rows(&r["childIds"]) {
                parents.entry(text(child)).or_default().push(id);
            }
        } else {
            live.push(id);
        }
    }
    while let Some(child) = live.pop() {
        if let Some(ids) = parents.remove(child) {
            live.extend(ids.into_iter().filter(|id| expired.remove(*id)));
        }
    }
    Ok(expired)
}

pub(in crate::projection) fn recover(r: &mut Value, now: &str) {
    r["attachmentState"] = "detached".into();
    match text(&r["executionState"]) {
        "active" | "starting" | "errored" => {
            let errored = r["executionState"] == "errored";
            r["executionState"] = if errored { "failed" } else { "cancelled" }.into();
            if r["exitCode"].is_null() {
                r["exitCode"] = (-1).into()
            }
            r["attentionState"] = if errored { "failed" } else { "interrupted" }.into();
            r["updatedAt"] = now.into();
        }
        "failed" if r["attentionState"].is_null() => r["attentionState"] = "failed".into(),
        "cancelled" if r["attentionState"].is_null() || r["attentionState"] == "stopping" => {
            r["attentionState"] = "stopped".into()
        }
        _ => {}
    }
}

pub(super) fn truth(r: &Value, ledger: &Value, scout_completed: bool) -> Value {
    let completed = number(&ledger["completedTurns"]);
    let mut pending = HashSet::new();
    let receipts: HashSet<_> = rows(&ledger["turns"])
        .iter()
        .filter_map(|turn| turn["data"]["turnNumber"].as_u64())
        .collect();
    let cancelled = rows(&ledger["turns"])
        .iter()
        .any(|turn| turn["data"]["turnNumber"] == 1 && turn["data"]["outcome"] == "cancelled");
    // Recovery arms an unresolved launch at target one. The completion
    // callback settles only its exact target, never every earlier target.
    if number(&ledger["canonicalTurns"]) == 0
        && !cancelled
        && completed != 1
        && !scout_completed
        && let Some(id) = r["initialInstructionId"].as_str()
    {
        pending.insert(id);
    }
    for target in rows(&ledger["instructionTargets"]) {
        let expected = number(&target["expectedTurn"]);
        if expected > completed
            && !receipts.contains(&expected)
            && !(scout_completed && expected == 1)
        {
            pending.insert(text(&target["instructionId"]));
        }
    }
    let scout = &r["scout"];
    let succeeded = scout["terminalState"] == "complete"
        && scout["reportState"] == "complete"
        && scout["canary"]["status"] == "verified";
    let mut result = json!({
        "completedTurns":completed.max(scout_completed as u64),
        "canonicalTurns":number(&ledger["canonicalTurns"]),
        "pendingInstructions":pending.len(), "composerOccupied":false, "modalOpen":false,
        "taskOutcome":if succeeded {"succeeded"} else {"unknown"}
    });
    let t = &r["termination"];
    let reason = text(&t["reason"]);
    let (state, detail) = if matches!(text(&t["kind"]), "session-limit" | "prompt-too-long") {
        result["providerLimit"] = json!({"kind":t["kind"],"reason":reason,"detail":t["detail"]});
        ("provider-limit", reason.to_owned())
    } else if scout["terminalState"] == "budget_exhausted" {
        (
            "stopped",
            "Scout budget exhausted before a decision card was verified".into(),
        )
    } else if scout["terminalState"] == "failed" {
        (
            "failed",
            "Scout failed without a verified decision card".into(),
        )
    } else if t["kind"] == "provider-fault" {
        ("errored", reason.to_owned())
    } else if crate::projection::shared::unobserved_process(r, &mut result) {
        return result;
    } else {
        match text(&r["executionState"]) {
            "cancelled" if r["attentionState"] == "interrupted" => (
                "interrupted",
                "Broker lost the previous process generation; its exit was not observed".into(),
            ),
            "failed" => {
                let status = if r["exitCode"].is_null() {
                    "abnormally".into()
                } else {
                    crate::jsjson::stringify(&r["exitCode"]).expect("numeric exit code")
                };
                ("failed", format!("Provider process exited {status}"))
            }
            "exited" if r["attentionState"] != "stopped" => (
                "exited",
                t["reason"]
                    .as_str()
                    .unwrap_or("Provider process exited cleanly")
                    .into(),
            ),
            _ => ("stopped", "Stopped on request".into()),
        }
    };
    result["state"] = state.into();
    result["terminal"] = true.into();
    result["detail"] = detail.into();
    result
}

// Startup writes run before Shared and the immutable projections are opened.
// Keep the selection and safety checks common with shadow recovery.
impl super::Sessions {
    pub(crate) fn retention_candidates(
        records: &[Value],
        policy: &Value,
        now: i64,
    ) -> Result<HashSet<String>> {
        expired(records, policy, now)
    }
    pub(crate) fn retention_pins(root: &std::path::Path) -> Result<indexmap::IndexSet<String>> {
        let mut bindings = crate::store::OrchestratorStore::new(root);
        let mut protected = bindings.retention_pins()?;
        super::pins::extend(root, &bindings.resident_state()?, &mut protected)?;
        Ok(protected)
    }
    pub(crate) fn recover_retained(record: &mut Value, now: &str) -> bool {
        let keys = ["executionState", "attentionState", "exitCode"];
        let before = keys.map(|key| record[key].clone());
        recover(record, now);
        before != keys.map(|key| record[key].clone())
    }
}

use super::Sessions;
use crate::projection::shared::{Cache, Shared};
use crate::store::{SessionStore, ThreadTranscriptStore};
use std::sync::{Arc, atomic::Ordering};

fn active_worker(r: &Value) -> bool {
    r["executionState"] == "active" && r["kind"] != "orchestrator"
}

impl Shared {
    // Writable registries own runtime objects independently of normalized
    // persistence. Derived views get immutable snapshots of these records.
    pub(in crate::projection) fn catalog_records(
        &self,
        config: &Value,
    ) -> Result<(Vec<Arc<Value>>, HashSet<String>)> {
        if let Some(runtime) = self.runtime.get() {
            return Ok((runtime.lock().values().cloned().collect(), HashSet::new()));
        }
        let records = SessionStore::new(&self.ctx.state_dir).load()?;
        let expired = expired(&records, &config["threadRetention"], self.started)?;
        Ok((records.into_iter().map(Arc::new).collect(), expired))
    }

    fn set_runtime(&self, records: impl Iterator<Item = Arc<Value>>) {
        if self
            .runtime
            .set(parking_lot::Mutex::new(
                records.map(|r| (text(&r["id"]).to_owned(), r)).collect(),
            ))
            .is_ok()
        {
            let rows = self.runtime.get().expect("installed above").lock();
            self.active_workers.store(
                rows.values().filter(|r| active_worker(r)).count() as u64,
                Ordering::Release,
            );
            drop(rows);
            *self.transcript.lock() = ThreadTranscriptStore::writable(&self.ctx.state_dir);
            self.invalidate(Cache::Catalog);
        }
    }

    pub(crate) fn committed_record(&self, id: &str, record: Option<&Value>) {
        let runtime = self.runtime.get().expect("writable session registry");
        let mut rows = runtime.lock();
        let prior = match record {
            Some(row) => rows.insert(id.to_owned(), Arc::new(row.clone())),
            None => rows.shift_remove(id),
        };
        // Status runs inline on the reactor. Publish capacity alongside the
        // runtime row, without taking any projection lock on the read side.
        let was_active = prior.as_deref().is_some_and(active_worker);
        let active = record.is_some_and(active_worker);
        if was_active != active {
            if active {
                self.active_workers.fetch_add(1, Ordering::Release);
            } else {
                self.active_workers.fetch_sub(1, Ordering::Release);
            }
        }
        drop(rows);
        self.invalidate(Cache::Catalog);
    }
}

impl Sessions {
    // Startup has already selected membership (including any global hold).
    #[cfg(test)]
    pub(crate) fn open_writable(ctx: Arc<super::ReadContext>) -> Result<Self> {
        let mut rows = SessionStore::new(&ctx.state_dir).load()?;
        let now = super::timestamp();
        for row in &mut rows {
            recover(row, &now)
        }
        Self::from_retained(ctx, rows)
    }
    pub(crate) fn from_retained(ctx: Arc<super::ReadContext>, rows: Vec<Value>) -> Result<Self> {
        let shared = Shared::new(ctx);
        // Even when the lifecycle outcome hasn't changed (and TS skips
        // the store write), a previous broker's clients are detached.
        shared.set_runtime(rows.into_iter().map(|mut row| {
            row["attachmentState"] = "detached".into();
            Arc::new(row)
        }));
        Self::from_shared(shared)
    }

    // Direct dispatchers begin with an already-selected view.
    pub(crate) fn enable_writes(&self) {
        if self.shared.runtime.get().is_none() {
            let view = self.current.lock();
            self.shared
                .set_runtime(view.catalog.values().map(|s| s.record.clone()));
        }
    }

    pub(crate) fn recover_scout(root: &std::path::Path, row: &mut Value, now: &str) -> bool {
        super::scout::recover_report(root, row, now).1
    }
}
