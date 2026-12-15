//! Broker-owned queue writes. No provider, subprocess or PTY in this path.
use super::{
    instructions::{reached, target},
    *,
};

fn eligible(r: &Value) -> bool {
    matches!(text(&r["status"]), "accepted" | "queued")
}

impl Feed {
    pub fn enqueue_broker(&self, request: &Value) -> MethodResult {
        self.serialized(|| {
            let id = text(&request["targetSessionId"]);
            self.sources().model.feed_session(id)?;
            let wake = request["submissionKind"] == "wake";
            if wake != request.get("wake").is_some() || wake && request["actorSessionId"] != id {
                return Err(internal("Invalid broker wake context"));
            }
            let mut store = InstructionStore::new(self.root());
            let prior = store
                .list(Some(id))
                .map_err(internal)?
                .into_iter()
                .find(|r| r["messageId"] == request["messageId"]);
            let r = if let Some(row) = prior {
                if row["submissionKind"] != "wake" || !eligible(&row) {
                    return Ok(row);
                }
                row
            } else {
                let now = self.now();
                let mut row = select(
                    request,
                    &[
                        "actorSessionId",
                        "targetSessionId",
                        "messageId",
                        "submissionKind",
                        "wake",
                    ],
                );
                row["message"] =
                    json!(text(&request["message"]).trim_matches(
                        |c: char| c == '\u{feff}' || c.is_whitespace() && c != '\u{85}'
                    ));
                row["id"] = json!(self.clock.id());
                row["status"] = json!("accepted");
                row["createdAt"] = json!(now);
                row["updatedAt"] = json!(now);
                row["brokerOwned"] = json!(true);
                row["hop"] = json!(0);
                self.put(&mut store, &row)?
            };
            self.flush_instructions(id)?;
            Ok(store.get(text(&r["id"])).map_err(internal)?.unwrap_or(r))
        })
    }

    pub fn flush_instructions(&self, id: &str) -> Result<Vec<Value>> {
        self.serialized(|| {
            let mut store = InstructionStore::new(self.root());
            // P2-MERGE(p2-strigoi): reserve resident routing key before selecting
            // unsettled records and delegate generation-specific attempts below.
            let records = store.list(Some(id)).map_err(internal)?;
            if records.iter().any(|r| {
                target(r) == id && r.get("logicalRecipient").is_some() && r["status"] == "rendered"
            }) {
                return Ok(vec![]);
            }
            let mut results = vec![];
            let mut blocker: Option<Value> = None;
            for mut r in records
                .into_iter()
                .filter(|r| target(r) == id && eligible(r))
            {
                if let Some(head) = &blocker {
                    let wake = r["submissionKind"] == "wake";
                    let hold = if head["status"] == "rendered" {
                        "composer-occupied"
                    } else {
                        head["holdReason"].as_str().unwrap_or("composer-occupied")
                    };
                    if wake && hold == "human-controller" {
                        results.push(self.try_deliver(&mut store, r)?);
                    } else {
                        remove(&mut r, &["holdDetail"]);
                        extend(&mut r, head, &["holdDetail"]);
                        r["holdReason"] = if wake && !hold.starts_with("wake-") {
                            json!(format!("wake-{hold}"))
                        } else {
                            json!(hold)
                        };
                        results.push(self.persist(&mut store, r, "queued")?);
                    }
                    continue;
                }
                let row = self.try_deliver(&mut store, r)?;
                let bypass = row.get("workflowRunId").is_some()
                    && row["holdReason"] == "STRIGOI_WORKFLOW_CONTINUATION_REQUIRED"
                    && row.get("renderedAt").is_none()
                    && row["submissionAttempt"]["outcome"] != "unknown";
                if !bypass
                    && !reached(text(&row["status"]))
                    && !matches!(text(&row["status"]), "undelivered" | "cancelled")
                {
                    blocker = Some(row.clone());
                }
                results.push(row);
            }
            Ok(results)
        })
    }

    fn persist(&self, store: &mut InstructionStore, mut r: Value, state: &str) -> MethodResult {
        if state != "queued" || eligible(&r) {
            r["status"] = json!(state);
        }
        r["updatedAt"] = json!(self.now());
        self.put(store, &r)
    }

    pub(super) fn try_deliver(&self, store: &mut InstructionStore, mut r: Value) -> MethodResult {
        let sources = self.sources();
        let id = target(&r).to_owned();
        let worker = match sources.model.feed_session(&id) {
            Ok(row) => Some(row),
            Err(e) if e.code == "SESSION_NOT_FOUND" => None,
            Err(e) => return Err(e),
        };
        if r["launch"] == true {
            let Some(w) =
                worker.filter(|w| matches!(text(&w["executionState"]), "starting" | "active"))
            else {
                if r["holdReason"] == "native-recovery-unavailable" {
                    return Ok(r);
                }
                r["holdReason"] = json!("worker-terminal");
                return self.persist(store, r, "undelivered");
            };
            if w["initialInstructionId"] == r["id"]
                && num(&w["pid"]) > 0
                && w["executionState"] == "active"
            {
                remove(&mut r, &["holdReason"]);
                r["expectedTurn"] = json!(1);
                r["renderedAt"] = w["updatedAt"].clone();
                return self.persist(store, r, "rendered");
            }
            r["holdReason"] = json!("provider-starting");
            return self.persist(store, r, "queued");
        }
        if r.get("deliveryAttemptAt").is_some() {
            r["holdReason"] = json!("delivery-outcome-unknown");
            r["holdDetail"] = json!(
                "Delivery attempt has no durable outcome. Inspect this instruction ID in the worker transcript before retrying; text will not be resent automatically"
            );
            return self.persist(store, r, "queued");
        }
        if r.get("logicalRecipient").is_some()
            || r.get("submissionAttempt").is_some()
            || !rows(&r["continuations"]).is_empty()
        {
            // P2-MERGE(p2-strigoi): prepare resident route and fence submissionAttempt
            // before admission. Do not retry as an ordinary session on routing failure.
            return Ok(r);
        }
        if worker.is_some_and(|w| {
            w["executionState"] == "cancelled" && w["attentionState"] == "interrupted"
        }) {
            r["holdReason"] = json!("worker-interrupted");
            r["holdDetail"] = json!(
                "Broker recovery lost the process generation. Resume this same session to retry the retained instruction; no replacement or automatic restart is performed"
            );
            return self.persist(store, r, "queued");
        }
        let source = if r["brokerOwned"] == true {
            "broker"
        } else if r.get("senderSessionId").is_some() && r["senderSessionId"] != r["actorSessionId"]
        {
            "worker"
        } else {
            "orchestrator"
        };
        let at = self.now();
        let mut attempt = r.clone();
        attempt["deliveryAttemptAt"] = json!(at);
        attempt["updatedAt"] = json!(self.now());
        self.put(store, &attempt)?;
        let Some(w) = worker else {
            r["holdReason"] = json!("worker-terminal");
            return self.persist(store, r, "undelivered");
        };
        if r["submissionKind"] == "wake"
            && let Some((reason, obsolete)) = self.wake_hold(&r)?
        {
            r["holdReason"] = json!(reason);
            return self.persist(store, r, if obsolete { "cancelled" } else { "queued" });
        }
        // P2-MERGE(p2-strigoi): wrap final admission in the resident gate.
        // P2-MERGE(p2-replay): persist the engine's instruction-state observation
        // (source, instructionId, holdReason, executionState) before the final receipt.
        let delivery = self.runtime.submit(&r, source).unwrap_or_else(|| {
            if matches!(text(&w["executionState"]), "active" | "starting") {
                Ok(json!({"state":"queued","hold":"provider-starting","detail":"Provider runtime unavailable"}))
            } else {
                Ok(json!({"state":"undelivered","hold":"worker-terminal","detail":"The worker is terminal and cannot consume this instruction"}))
            }
        });
        let result = match delivery {
            Ok(d) => d,
            Err(e) => {
                let (state, reason) = match e.code.as_str() {
                    "SESSION_BUSY" => ("queued", "human-controller"),
                    "SESSION_NOT_FOUND" => ("undelivered", "worker-terminal"),
                    "WORKER_BUDGET_EXHAUSTED" => ("undelivered", "worker-budget-exhausted"),
                    "CAPABILITY_DENIED" | "ACTOR_NOT_AUTHORIZED" | "OWNERSHIP_LOST" => {
                        ("queued", e.code.as_str())
                    }
                    code if code.starts_with("STRIGOI_") || code.starts_with("wake-") => {
                        ("queued", code)
                    }
                    _ => {
                        r["deliveryAttemptAt"] = json!(at);
                        r["holdDetail"] = json!(
                            "Delivery attempt failed with uncertain write outcome. Inspect the retained instruction ID and provider transcript before retrying; text will not be resent automatically"
                        );
                        ("queued", "delivery-outcome-unknown")
                    }
                };
                r["holdReason"] = json!(reason);
                return self.persist(store, r, state);
            }
        };
        let state = text(&result["state"]);
        remove(&mut r, &["holdDetail"]);
        match state {
            "queued" | "undelivered" => {
                if let Some(reason) = result["hold"].as_str() {
                    r["holdReason"] = if r["submissionKind"] == "wake" {
                        json!(format!("wake-{reason}"))
                    } else {
                        json!(reason)
                    };
                }
                if let Some(detail) = result.get("detail") {
                    r["holdDetail"] = detail.clone();
                }
            }
            "rendered" => {
                remove(&mut r, &["holdReason"]);
                r["renderedAt"] = result["at"].clone();
                extend(&mut r, &result, &["expectedTurn"]);
            }
            _ => return Err(internal("Invalid delivery receipt")),
        }
        self.persist(store, r, state)
    }

    pub fn recover_launch_instructions(&self) -> Result<()> {
        self.serialized(|| {
            let mut store = InstructionStore::new(self.root());
            for mut row in store.list_unsettled().map_err(internal)? {
                let Some(native) = row["launch"].as_bool() else {
                    continue;
                };
                let id = text(&row["targetSessionId"]).to_owned();
                if native {
                    let ledger = self.ledger(&id)?;
                    let cancelled = rows(&ledger["turns"]).iter().any(|r| {
                        r["data"]["turnNumber"] == 1 && r["data"]["outcome"] == "cancelled"
                    });
                    if cancelled
                        || num(&ledger["canonicalTurns"])
                            >= row["expectedTurn"].as_u64().unwrap_or(1)
                    {
                        remove(&mut row, &["holdReason"]);
                        if !cancelled {
                            let at = self.now();
                            if row.get("submittedAt").is_none() {
                                row["submittedAt"] = json!(at);
                            }
                            row["completedAt"] = json!(at);
                        }
                        self.persist(
                            &mut store,
                            row,
                            if cancelled { "cancelled" } else { "completed" },
                        )?;
                        continue;
                    }
                    if self.runtime.recovery_pending(&id) {
                        row["holdReason"] = json!("native-recovery-unavailable");
                        self.persist(&mut store, row, "queued")?;
                        continue;
                    }
                }
                let sources = self.sources();
                match sources.model.feed_session(&id) {
                    Ok(w) if matches!(text(&w["executionState"]), "starting" | "active") => {
                        if eligible(&row) {
                            self.try_deliver(&mut store, row)?;
                        }
                    }
                    Err(e) if e.code != "SESSION_NOT_FOUND" => return Err(e),
                    _ => {
                        row["holdReason"] = json!("worker-terminal");
                        self.persist(&mut store, row, "undelivered")?;
                    }
                }
            }
            Ok(())
        })
    }
}

impl Feed {
    fn wake_hold(&self, row: &Value) -> Result<Option<(&'static str, bool)>> {
        let wake = &row["wake"];
        let cid = text(&wake["controllerId"]);
        let epoch = wake["attentionEpoch"].as_str();
        let r = self.reconcile(cid, epoch)?;
        let Some(epoch) = epoch else {
            return Ok((!r.is_null()).then_some(("attention-owns-wake-policy", true)));
        };
        let actor = text(&row["targetSessionId"]);
        if r["status"] != "armed"
            || r["epoch"] != epoch
            || r["pendingIntent"]["messageId"] != row["messageId"]
            || r["actorSessionId"] != actor
        {
            return Ok(Some(("attention-obsolete", true)));
        }
        let sources = self.sources();
        let Some(b) = sources.model.feed_binding(actor, true)? else {
            return Ok(Some(("attention-authority-lost", true)));
        };
        if r["recovery"] != "ready" {
            return Ok(Some(("attention-missing-process", false)));
        }
        if self.runtime.stopping(actor) {
            return Ok(Some(("attention-stopped", true)));
        }
        for a in rows(&r["authorities"]) {
            let id = text(&a["sessionId"]);
            let held = sources.model.feed_held(&b, id)? == a["leaseVersion"].as_u64();
            let lost = rows(&r["gaps"]).iter().any(|g| {
                g["sessionId"] == id
                    && matches!(text(&g["reason"]), "supervision-lost" | "worker-missing")
            });
            if held == lost {
                return Ok(Some(("attention-source-changed", false)));
            }
        }
        if self.inbox()?.policy(cid)["wake"] == "off" {
            self.update(cid, |current| {
                let mut next = current.cloned().unwrap_or_default();
                if next["epoch"] == epoch && next["pendingIntent"]["messageId"] == row["messageId"]
                {
                    next["updatedAt"] = json!(self.now());
                    if next.get("lastWake").is_some() {
                        next["lastWake"]["holdReason"] = json!("notification-wake-off")
                    }
                }
                Ok(next)
            })?;
            return Ok(Some(("notification-wake-off", false)));
        }
        Ok(None)
    }
}
