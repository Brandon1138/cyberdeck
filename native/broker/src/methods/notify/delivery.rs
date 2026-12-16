//! Broker-owned queue writes. No provider, subprocess or PTY in this path.
use super::{instructions::reached, *};

// A live renderer can hand back the remainder of an already-fenced
// attempt. Only the outer blocking worker runs it, outside all admission
// scopes and binding authority. Never put the continuation in a queue.
type Finish = Box<dyn FnOnce() -> MethodResult>;
pub(crate) enum Render {
    Held(Value),
    Written(Finish),
}
struct Prepared<'a> {
    target: &'a str,
    instruction: &'a str,
    render: &'a mut dyn FnMut(&Value, &str) -> Result<Render>,
    finish: Option<Finish>,
}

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
            let prior = self
                .instruction_list(Some(id))?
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
                self.put(&row)?
            };
            self.flush_instructions(id)?;
            Ok(self.instruction(text(&r["id"]))?.unwrap_or(r))
        })
    }

    pub fn flush_instructions(&self, id: &str) -> Result<Vec<Value>> {
        if self.defer(id) {
            return Ok(vec![]);
        }
        self.flush(id, None)
    }

    /// Re-enter with a stack-local preflight token. No competing or nested
    /// flush can claim it. Always finish a write, even on a later queue error.
    pub(crate) fn flush_prepared(
        &self,
        id: &str,
        instruction: &str,
        mut render: impl FnMut(&Value, &str) -> Result<Render>,
    ) -> Result<Vec<Value>> {
        let mut prepared = Prepared {
            target: id,
            instruction,
            render: &mut render,
            finish: None,
        };
        let mut rows = self.flush(id, Some(&mut prepared));
        if let Some(finish) = prepared.finish {
            // Every error here is after the terminal write. Even an
            // otherwise retryable code must preserve the attempt fence.
            let delivery = finish().map_err(|e| internal(e.message));
            let settled = self.serialized(|| {
                let mut row = self
                    .instruction(instruction)?
                    .ok_or_else(|| internal("Missing delivery attempt"))?;
                if !eligible(&row) || instructions::target(&row) != id {
                    // A concurrent provider acknowledgment or terminal transition wins.
                    return Ok(row);
                }
                let attempted = row
                    .get("deliveryAttemptAt")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                remove(&mut row, &["deliveryAttemptAt"]);
                self.settle_delivery(row, attempted, delivery)
            })?;
            if let Ok(rows) = &mut rows
                && let Some(row) = rows.iter_mut().find(|r| r["id"] == instruction)
            {
                *row = settled;
            }
        }
        rows
    }

    fn flush(&self, id: &str, mut prepared: Option<&mut Prepared<'_>>) -> Result<Vec<Value>> {
        self.serialized(|| {
            let records = self.candidates(id)?;
            if records
                .iter()
                .any(|r| r.get("logicalRecipient").is_some() && r["status"] == "rendered")
            {
                return Ok(vec![]);
            }
            let mut results = vec![];
            let mut blocker: Option<Value> = None;
            for mut r in records.into_iter().filter(eligible) {
                if let Some(head) = &blocker {
                    let wake = r["submissionKind"] == "wake";
                    let hold = if head["status"] == "rendered" {
                        "composer-occupied"
                    } else {
                        head["holdReason"].as_str().unwrap_or("composer-occupied")
                    };
                    if wake && hold == "human-controller" {
                        results.push(self.try_deliver(r, prepared.as_deref_mut())?);
                    } else {
                        remove(&mut r, &["holdDetail"]);
                        extend(&mut r, head, &["holdDetail"]);
                        r["holdReason"] = if wake && !hold.starts_with("wake-") {
                            json!(format!("wake-{hold}"))
                        } else {
                            json!(hold)
                        };
                        results.push(self.persist(r, "queued")?);
                    }
                    continue;
                }
                let row = self.try_deliver(r, prepared.as_deref_mut())?;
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

    fn persist(&self, mut r: Value, state: &str) -> MethodResult {
        if state != "queued" || eligible(&r) {
            r["status"] = json!(state);
        }
        r["updatedAt"] = json!(self.now());
        self.put(&r)
    }

    fn try_deliver(&self, mut r: Value, mut prepared: Option<&mut Prepared<'_>>) -> MethodResult {
        if r["launch"] == true {
            let sources = self.sources();
            let worker = sources.model.feed_session(text(&r["targetSessionId"])).ok();
            let Some(w) =
                worker.filter(|w| matches!(text(&w["executionState"]), "starting" | "active"))
            else {
                if r["holdReason"] == "native-recovery-unavailable" {
                    return Ok(r);
                }
                r["holdReason"] = json!("worker-terminal");
                return self.persist(r, "undelivered");
            };
            if w["initialInstructionId"] == r["id"]
                && num(&w["pid"]) > 0
                && w["executionState"] == "active"
            {
                remove(&mut r, &["holdReason"]);
                r["expectedTurn"] = json!(1);
                r["renderedAt"] = w["updatedAt"].clone();
                return self.persist(r, "rendered");
            }
            r["holdReason"] = json!("provider-starting");
            return self.persist(r, "queued");
        }
        if r.get("deliveryAttemptAt").is_some() {
            r["holdReason"] = json!("delivery-outcome-unknown");
            r["holdDetail"] = json!(
                "Delivery attempt has no durable outcome. Inspect this instruction ID in the worker transcript before retrying; text will not be resent automatically"
            );
            return self.persist(r, "queued");
        }
        let mut attempted = None;
        let source = if r["brokerOwned"] == true {
            "broker"
        } else if r.get("senderSessionId").is_some() && r["senderSessionId"] != r["actorSessionId"]
        {
            "worker"
        } else {
            "orchestrator"
        };
        let delivery = (|| {
            let (next, resident) = self.route(&mut r)?;
            let id = text(&next["targetSessionId"]);
            let sources = self.sources();
            let worker = sources.model.feed_session(id);
            let live = prepared
                .as_deref_mut()
                .filter(|p| p.target == id && p.instruction == next["id"]);
            if live.is_none()
                && !self.runtime.recovered_session(id)
                && let Some(held) = self.runtime.preflight(&next)
            {
                return Ok(held);
            }
            if !resident {
                if worker.as_ref().is_ok_and(|w| {
                    w["executionState"] == "cancelled" && w["attentionState"] == "interrupted"
                }) {
                    return Ok(json!({"state":"queued","hold":"worker-interrupted",
                        "detail":"Broker recovery lost the process generation. Resume this same session to retry the retained instruction; no replacement or automatic restart is performed"}));
                }
                let at = self.now();
                let mut attempt = r.clone();
                attempt["deliveryAttemptAt"] = json!(at);
                self.persist(attempt, text(&r["status"]))?;
                attempted = Some(at);
            }
            let worker = worker?;
            if self.runtime.recovered_session(id) {
                return self.recovered_delivery(&next, worker, source);
            }
            self.submit_admitted(&mut r, &next, resident, || {
                let Some(live) = live else {
                    return self.runtime.submit(&next, source);
                };
                Some((live.render)(&next, source).map(|render| match render {
                    Render::Held(result) => result,
                    Render::Written(finish) => {
                        live.finish = Some(finish);
                        Value::Null
                    }
                }))
            })
        })();
        if prepared.is_some_and(|p| p.instruction == r["id"] && p.finish.is_some()) {
            return self
                .instruction(text(&r["id"]))?
                .ok_or_else(|| internal("Missing delivery attempt"));
        }
        self.settle_delivery(r, attempted, delivery)
    }

    fn settle_delivery(
        &self,
        mut r: Value,
        attempted: Option<String>,
        delivery: MethodResult,
    ) -> MethodResult {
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
                        // Residents already have a durable unknown submissionAttempt.
                        // Only ordinary deliveries get a deliveryAttemptAt hold.
                        let Some(at) = attempted else { return Err(e) };
                        r["deliveryAttemptAt"] = json!(at);
                        r["holdDetail"] = json!(
                            "Delivery attempt failed with uncertain write outcome. Inspect the retained instruction ID and provider transcript before retrying; text will not be resent automatically"
                        );
                        ("queued", "delivery-outcome-unknown")
                    }
                };
                r["holdReason"] = json!(reason);
                return self.persist(r, state);
            }
        };
        let state = text(&result["state"]);
        if let Some(reason) = result.get("wakeHold") {
            r["holdReason"] = reason.clone();
            return self.persist(r, state);
        }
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
        self.persist(r, state)
    }

    pub fn recover_launch_instructions(&self) -> Result<()> {
        self.serialized(|| {
            for mut row in self.unsettled()? {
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
                        self.persist(row, if cancelled { "cancelled" } else { "completed" })?;
                        continue;
                    }
                    if self.runtime.recovery_pending(&id) {
                        row["holdReason"] = json!("native-recovery-unavailable");
                        self.persist(row, "queued")?;
                        continue;
                    }
                }
                let sources = self.sources();
                match sources.model.feed_session(&id) {
                    Ok(w) if matches!(text(&w["executionState"]), "starting" | "active") => {
                        if eligible(&row) {
                            self.try_deliver(row, None)?;
                        }
                    }
                    Err(e) if e.code != "SESSION_NOT_FOUND" => return Err(e),
                    _ => {
                        row["holdReason"] = json!("worker-terminal");
                        self.persist(row, "undelivered")?;
                    }
                }
            }
            Ok(())
        })
    }
}

impl Feed {
    pub(super) fn wake_hold(&self, row: &Value) -> Result<Option<(&'static str, bool)>> {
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
