use super::actors::allows;
use super::*;
use std::cmp::Reverse;

pub(super) struct Catalog {
    rows: IndexMap<String, Arc<Value>>,
    thread_order: OnceLock<Vec<usize>>,
    pub(super) legacy: Arc<Vec<Value>>,
    turns: HashMap<String, Lazy<Turns>>,
    scout_completions: HashSet<String>,
}

impl Catalog {
    // Keep catalog order for other readers. Build this index only once per
    // immutable generation and share it across scopes, pages and views.
    fn newest_threads(&self) -> impl Iterator<Item = &Value> {
        let order = self.thread_order.get_or_init(|| {
            let mut indices: Vec<_> = (0..self.rows.len()).collect();
            indices.sort_by_cached_key(|&i| {
                let row = &self.rows[i];
                // Session timestamps are UTC. Preserve fractions smaller than
                // a millisecond and treat .1Z, .100Z etc. as the same instant.
                let utc = text(&row["createdAt"]).trim_end_matches('Z');
                let created = if utc.contains('.') {
                    utc.trim_end_matches('0').trim_end_matches('.')
                } else {
                    utc
                };
                (Reverse(created), text(&row["id"]))
            });
            indices
        });
        order.iter().map(|&i| self.rows[i].as_ref())
    }
}

struct Turns {
    truth: Value,
    deliverable: Vec<u64>,
}

impl Agents {
    pub(super) fn catalog(&self) -> Result<&IndexMap<String, Arc<Value>>> {
        Ok(&self.recovered()?.rows)
    }

    pub(super) fn recovered(&self) -> Result<&Catalog> {
        cached(&self.catalog, || {
            let source = self.shared.catalog().map_err(store_error)?;
            let mut rows: IndexMap<_, _> = source
                .records
                .iter()
                .map(|r| (text(&r["id"]).to_owned(), r.clone()))
                .collect();
            let at = self.started;
            let expired = &source.expired;
            // Startup skips retirement when evidence cannot be verified.
            if !expired.is_empty()
                && let Ok(pins) = self.pins()
            {
                rows.retain(|id, _| !expired.contains(id) || pins.contains(id));
            }
            let legacy = source.legacy(|id| rows.contains_key(id));
            let mut scout_completions = HashSet::new();
            let mut turns = HashMap::new();
            for (id, row) in &mut rows {
                if row["profile"] == "scout" && scout::recover(self.root(), Arc::make_mut(row), at)
                {
                    scout_completions.insert(id.clone());
                }
                turns.insert(id.clone(), OnceLock::new());
            }
            Ok(Catalog {
                rows,
                thread_order: OnceLock::new(),
                legacy,
                turns,
                scout_completions,
            })
        })
    }

    pub(super) fn session(&self, id: &str) -> Result<&Value> {
        self.catalog()?.get(id).map(Arc::as_ref).ok_or_else(|| {
            RpcError::new("SESSION_NOT_FOUND", format!("Session {id} was not found"))
        })
    }

    pub(super) fn truth(&self, r: &Value) -> MethodResult {
        Ok(self.turns(r)?.truth.clone())
    }

    // Never cache a live observation in the immutable completion ledger.
    pub(super) fn observe_session(&self, r: &Value) -> Option<(Value, Value)> {
        if !r["exitCode"].is_null() {
            return None;
        }
        self.shared.observe.get()?(text(&r["id"]), r)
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
                .shared
                .transcript
                .lock()
                .read_completion_ledger(id)
                .map_err(store_error)?;
            let ledger = jsjson::Document(ledger);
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
        for r in self.recovered()?.newest_threads() {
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
            let (live_record, truth) = match self.observe_session(r) {
                Some((record, truth)) => (Some(record), Some(truth)),
                None => (None, self.truth(r).ok()),
            };
            let r = live_record.as_ref().unwrap_or(r);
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
            if let Some(t) = truth {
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

#[test]
fn an_unobserved_active_generation_is_neither_finished_nor_working() {
    let ledger = json!({"completedTurns":3, "canonicalTurns":3});
    let mut row = json!({"executionState":"active", "attentionState":"working", "exitCode":null});
    for (execution, attention, expected) in [
        ("starting", "working", "starting"),
        ("active", "working", "unknown"),
        ("active", "stopping", "stopping"),
    ] {
        row["executionState"] = execution.into();
        row["attentionState"] = attention.into();
        let t = truth(&row, &ledger);
        assert_eq!(t["state"], expected);
        assert_eq!(t["terminal"], false);
        assert_eq!(t["completedTurns"], 3);
        assert_eq!(t["taskOutcome"], "unknown");
    }
    row["termination"] = json!({"kind":"session-limit","reason":"Quota exceeded"});
    let limited = truth(&row, &ledger);
    assert_eq!(limited["state"], "provider-limit");
    assert_eq!(limited["terminal"], true);
    let exited = truth(&json!({"executionState":"exited","exitCode":0}), &ledger);
    assert_eq!(exited["state"], "exited");
    assert_eq!(exited["terminal"], true);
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
    } else if crate::projection::shared::unobserved_process(r, &mut out) {
        return out;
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
