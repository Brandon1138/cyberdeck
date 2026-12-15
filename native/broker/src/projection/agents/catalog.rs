use super::actors::allows;
use super::*;

pub(super) struct Catalog {
    rows: Rows,
    pub(super) legacy: Vec<Value>,
    turns: HashMap<String, Lazy<Turns>>,
    scout_completions: HashSet<String>,
}

struct Turns {
    truth: Value,
    deliverable: Vec<u64>,
}

impl Agents {
    pub(super) fn catalog(&self) -> Result<&Rows> {
        Ok(&self.recovered()?.rows)
    }

    pub(super) fn recovered(&self) -> Result<&Catalog> {
        cached(&self.catalog, || {
            let records = store::SessionStore::new(self.root())
                .load()
                .map_err(store_error)?;
            let mut rows: Rows = records
                .into_iter()
                .map(|r| (text(&r["id"]).to_owned(), r))
                .collect();
            let at = self.started;
            let expired = expired(&rows, &self.config()?["threadRetention"], at);
            // Startup skips retirement when evidence cannot be verified.
            if !expired.is_empty()
                && let Ok(pins) = self.pins()
            {
                rows.retain(|id, _| !expired.contains(id) || pins.contains(id));
            }
            // Migration 0001 uses pre-recovery execution and attention fields.
            let legacy = rows
                .values()
                .filter(|r| r["kind"] != "orchestrator")
                .map(|r| {
                    select(
                        r,
                        &[
                            "id",
                            "kind",
                            "parentSessionId",
                            "cwd",
                            "createdAt",
                            "executionState",
                            "attentionState",
                            "exitCode",
                        ],
                    )
                })
                .collect();
            let mut scout_completions = HashSet::new();
            let mut turns = HashMap::new();
            for (id, row) in &mut rows {
                recover(row, at);
                if scout::recover(self.root(), row, at) {
                    scout_completions.insert(id.clone());
                }
                turns.insert(id.clone(), OnceLock::new());
            }
            Ok(Catalog {
                rows,
                legacy,
                turns,
                scout_completions,
            })
        })
    }

    pub(super) fn session(&self, id: &str) -> Result<&Value> {
        self.catalog()?.get(id).ok_or_else(|| {
            RpcError::new("SESSION_NOT_FOUND", format!("Session {id} was not found"))
        })
    }

    pub(super) fn truth(&self, r: &Value) -> MethodResult {
        Ok(self.turns(r)?.truth.clone())
    }

    pub(super) fn would_deliver(&self, target: &Value, turn: u64) -> Result<bool> {
        Ok(target["scout"]["terminalState"] != "budget_exhausted"
            && self.turns(target)?.deliverable.contains(&turn))
    }

    // Transcripts on this copy are immutable. Avoid cloning whole turns or
    // re-opening missing ledger files for every event page and inbox read.
    fn turns(&self, r: &Value) -> Result<&Turns> {
        let id = text(&r["id"]);
        let catalog = self.recovered()?;
        let slot = catalog
            .turns
            .get(id)
            .ok_or_else(|| internal("Missing session projection"))?;
        cached(slot, || {
            let ledger = self
                .transcript
                .lock()
                .read_completion_ledger(id)
                .map_err(store_error)?;
            let receipts = array(&ledger["turns"]);
            let mut deliverable: Vec<_> = receipts
                .iter()
                .filter(|t| t["data"]["outcome"] != "cancelled")
                .map(|t| num(&t["data"]["turnNumber"]))
                .collect();
            let mut truth = truth(r, &ledger);
            if catalog.scout_completions.contains(id) {
                truth["completedTurns"] = json!(num(&truth["completedTurns"]).max(1));
                if receipts.len() < 64 && !receipts.iter().any(|e| e["data"]["turnNumber"] == 1) {
                    deliverable.push(1);
                }
            }
            Ok(Turns { truth, deliverable })
        })
    }

    pub(crate) fn threads(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let b = self.require_binding(actor)?;
        if !allows(&b, "thread.list", None, b["scope"]["cwd"].as_str()) {
            return Err(RpcError::new(
                "CAPABILITY_DENIED",
                "thread.list is outside this orchestrator's grant",
            ));
        }
        let scope = &b["grant"]["scope"];
        let cursor = num(&p["cursor"]) as usize;
        let mut threads = Vec::new();
        let mut total = 0;
        for r in self.catalog()?.values() {
            if r["id"] == actor
                || !(scope["kind"] == "fleet"
                    || (scope["kind"] == "workspace" && scope["cwd"] == r["cwd"]))
            {
                continue;
            }
            total += 1;
            if total <= cursor || threads.len() >= num(&p["limit"]) as usize {
                continue;
            }
            let full = p["view"] == "full";
            let mut row = if full {
                let mut out = r.clone();
                if let Some(fields) = out.as_object_mut() {
                    fields.shift_remove("launchRecord");
                }
                if let Some(s) = r["latestPreview"].as_str() {
                    out["latestPreview"] = json!(truncate(s, 200))
                }
                out
            } else {
                select(
                    r,
                    &["id", "name", "provider", "executionState", "attentionState"],
                )
            };
            if let Ok(t) = self.truth(r) {
                row["truth"] = t
            }
            if !full {
                extend(&mut row, r, &["termination"])
            }
            threads.push(row);
        }
        let returned = threads.len();
        let mut out = json!({"view":p["view"],"threads":[],"total":total,"cursor":cursor,"returned":returned});
        out["threads"] = Value::Array(threads);
        if cursor + returned < total {
            out["nextCursor"] = json!(cursor + returned)
        }
        Ok(out)
    }
}

fn expired(rows: &Rows, policy: &Value, at: i64) -> HashSet<String> {
    let keep_pinned = policy["keepPinned"] != false;
    let count = policy.get("maxThreads").map_or(Some(200), Value::as_u64);
    let cutoff = policy
        .get("maxAgeDays")
        .map_or(Some(7.0), Value::as_f64)
        .map(|d| at as f64 - d * 86_400_000.0);
    let mut candidates: Vec<_> = rows
        .values()
        .filter(|r| {
            !r["exitCode"].is_null()
                && matches!(
                    text(&r["executionState"]),
                    "failed" | "cancelled" | "exited"
                )
                && !(keep_pinned && r["pinned"] == true)
        })
        .map(|r| {
            (
                text(&r["id"]),
                r.get("meaningfulUpdatedAt").unwrap_or(&r["updatedAt"]),
            )
        })
        .collect();
    candidates.sort_by(|a, b| text(b.1).cmp(text(a.1)));
    let mut removed: HashSet<_> = candidates
        .into_iter()
        .enumerate()
        .filter(|(i, (_, stamp))| {
            count.is_some_and(|max| *i as u64 >= max)
                || cutoff.is_some_and(|min| (millis(stamp) as f64) < min)
        })
        .map(|(_, (id, _))| id.to_owned())
        .collect();
    loop {
        let rescued: Vec<_> = removed
            .iter()
            .filter(|id| {
                array(&rows[*id]["childIds"])
                    .iter()
                    .any(|child| rows.contains_key(text(child)) && !removed.contains(text(child)))
            })
            .cloned()
            .collect();
        if rescued.is_empty() {
            return removed;
        }
        for id in rescued {
            removed.remove(&id);
        }
    }
}

fn recover(r: &mut Value, at: i64) {
    r["attachmentState"] = json!("detached");
    match text(&r["executionState"]) {
        "active" | "starting" | "errored" => {
            let fault = r["executionState"] == "errored";
            r["executionState"] = json!(if fault { "failed" } else { "cancelled" });
            if r["exitCode"].is_null() {
                r["exitCode"] = json!(-1)
            }
            r["attentionState"] = json!(if fault { "failed" } else { "interrupted" });
            r["updatedAt"] = json!(iso(at));
        }
        "failed" if r["attentionState"].is_null() => r["attentionState"] = json!("failed"),
        "cancelled" if r["attentionState"].is_null() || r["attentionState"] == "stopping" => {
            r["attentionState"] = json!("stopped")
        }
        _ => {}
    }
}

// Recovered processes have no PTY, occupied composer or modal. Durable
// termination, Scout verdict and completion evidence survive the restart.
fn truth(r: &Value, ledger: &Value) -> Value {
    let scout = &r["scout"];
    let success = scout["terminalState"] == "complete"
        && scout["reportState"] == "complete"
        && scout["canary"]["status"] == "verified";
    let completed = num(&ledger["completedTurns"]);
    let mut pending = HashSet::new();
    if completed == 0
        && let Some(id) = r["initialInstructionId"].as_str()
    {
        pending.insert(id);
    }
    for target in array(&ledger["instructionTargets"]) {
        if num(&target["expectedTurn"]) > completed {
            pending.insert(text(&target["instructionId"]));
        }
    }
    let native = array(&ledger["turns"])
        .iter()
        .filter(|t| t["data"]["transport"] == "provider-native")
        .count() as u64;
    let mut out = json!({"completedTurns":completed,"canonicalTurns":native.max(num(&ledger["canonicalTurns"])),"pendingInstructions":pending.len(),"composerOccupied":false,"modalOpen":false,"taskOutcome":if success{"succeeded"}else{"unknown"}});
    let term = &r["termination"];
    let failure;
    let (state, detail) = if matches!(text(&term["kind"]), "session-limit" | "prompt-too-long") {
        out["providerLimit"] = select(term, &["kind", "reason", "detail"]);
        ("provider-limit", text(&term["reason"]))
    } else if scout["terminalState"] == "budget_exhausted" {
        (
            "stopped",
            "Scout budget exhausted before a decision card was verified",
        )
    } else if scout["terminalState"] == "failed" {
        ("failed", "Scout failed without a verified decision card")
    } else if term["kind"] == "provider-fault" {
        ("errored", text(&term["reason"]))
    } else if r["executionState"] == "cancelled" && r["attentionState"] == "interrupted" {
        (
            "interrupted",
            "Broker lost the previous process generation; its exit was not observed",
        )
    } else if r["executionState"] == "failed" {
        failure = format!(
            "Provider process exited {}",
            r["exitCode"]
                .as_i64()
                .map_or_else(|| "abnormally".to_string(), |n| n.to_string())
        );
        ("failed", failure.as_str())
    } else if r["executionState"] == "cancelled" || r["attentionState"] == "stopped" {
        ("stopped", "Stopped on request")
    } else {
        (
            "exited",
            term["reason"]
                .as_str()
                .unwrap_or("Provider process exited cleanly"),
        )
    };
    out["state"] = json!(state);
    out["terminal"] = json!(true);
    out["detail"] = json!(detail);
    out
}
