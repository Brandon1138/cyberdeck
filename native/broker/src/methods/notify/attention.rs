use super::*;

fn stale() -> RpcError {
    RpcError::new(
        "STALE_ATTENTION_EPOCH",
        "Wait epoch has changed; this operation cannot affect it",
    )
}
fn require_epoch<'a>(row: Option<&'a Value>, b: &Value, epoch: &str) -> Result<&'a Value> {
    let current = row.filter(|r| r["epoch"] == epoch).ok_or_else(stale)?;
    if current["actorSessionId"] != b["sessionId"] || current["bindingKey"] != b["key"] {
        return Err(RpcError::new(
            "ACTOR_BINDING_ORPHANED",
            "Wait belongs to another binding",
        ));
    }
    Ok(current)
}
fn allowed(b: &Value, cap: &str) -> bool {
    Agents::feed_allows(b, cap, b["sessionId"].as_str(), &b["cwd"])
}

impl Feed {
    pub(super) fn update(
        &self,
        cid: &str,
        mut change: impl FnMut(Option<&Value>) -> MethodResult,
    ) -> MethodResult {
        loop {
            let prior = records::get(self.root(), cid).map_err(store_error)?;
            let next = change(prior.as_ref())?;
            if next.is_null() {
                return Ok(next);
            }
            if let Some(record) =
                records::publish_observed(self.root(), cid, prior.as_ref(), &next, &self.evidence)
                    .map_err(store_error)?
            {
                self.remember(&record);
                return Ok(record);
            }
        }
    }

    fn require(&self, actor: &str, cap: &str) -> MethodResult {
        let binding = self
            .sources()
            .model
            .feed_binding(actor, true)?
            .ok_or_else(|| {
                RpcError::new(
                    "ACTOR_NOT_AUTHORIZED",
                    "Attention requires a bound orchestrator",
                )
            })?;
        if !allowed(&binding, cap) {
            return Err(RpcError::new(
                "CAPABILITY_DENIED",
                format!("Attention requires {cap}"),
            ));
        }
        Ok(binding)
    }
    fn revalidate(&self, b: &Value, cap: &str) -> Result<()> {
        let current = self.require(text(&b["sessionId"]), cap)?;
        if current["key"] != b["key"] {
            return Err(RpcError::new(
                "ACTOR_BINDING_ORPHANED",
                "Orchestrator binding changed during the operation",
            ));
        }
        if current["grant"] != b["grant"] {
            return Err(RpcError::new(
                "CAPABILITY_DENIED",
                "Orchestrator grant changed during the operation",
            ));
        }
        Ok(())
    }
    fn readable(&self, b: &Value, r: &Value) -> Result<()> {
        let sources = self.sources();
        for a in rows(&r["authorities"]) {
            let id = text(&a["sessionId"]);
            let cwd = match sources.model.feed_session(id) {
                Ok(worker) => &worker["cwd"],
                Err(e) if e.code == "SESSION_NOT_FOUND" => &a["cwd"],
                Err(e) => return Err(e),
            };
            if !Agents::feed_allows(b, "thread.read", Some(id), cwd) {
                return Err(RpcError::new(
                    "CAPABILITY_DENIED",
                    "Wait sources are outside the current read grant",
                ));
            }
        }
        Ok(())
    }
    fn active<'a>(&self, row: Option<&'a Value>, b: &Value, epoch: &str) -> Result<&'a Value> {
        let r = require_epoch(row, b, epoch)?;
        if r["status"] != "armed" {
            return Err(RpcError::new(
                "ATTENTION_CANCELLED",
                "This wait has been cancelled",
            ));
        }
        self.revalidate(b, "thread.read")?;
        self.readable(b, r)?;
        Ok(r)
    }
    pub(super) fn cancelled(&self, r: &Value, reason: &str) -> Value {
        let mut next = r.clone();
        remove(&mut next, &["pendingIntent"]);
        next["status"] = json!("cancelled");
        next["cancelledAt"] = json!(self.now());
        next["cancelReason"] = json!(reason);
        next["updatedAt"] = json!(self.now());
        if next.get("lastWake").is_some() {
            next["lastWake"]["holdReason"] = json!("attention-cancelled");
        }
        next
    }
    pub(super) fn arm(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let binding = self.require(actor, "thread.enqueue")?;
        let cid = Agents::feed_controller(&binding);
        let hash = digest(p)?;
        let record = self.update(&cid, |current| {
            self.revalidate(&binding, "thread.enqueue")?;
            let old = current.unwrap_or(&Value::Null);
            if old["armMutationId"] == p["mutationId"] {
                if old["armRequestHash"] != hash {
                    return Err(RpcError::new("MUTATION_ID_CONFLICT", "Arm mutation ID reused with another request"));
                }
                return Ok(old.clone());
            }
            if current.is_some() && old["epoch"] != p["previousEpoch"] {
                return Err(RpcError::new(
                    "ATTENTION_ALREADY_ARMED",
                    format!(
                        "Current attention epoch={} status={}. Pass this previousEpoch to replace the prior wait, including a cancelled wait",
                        text(&old["epoch"]),
                        text(&old["status"])
                    ),
                ));
            }
            if p.get("previousEpoch").is_some() && old["epoch"] != p["previousEpoch"] {
                return Err(stale());
            }
            let statement = select(p, &["objective", "targets", "nextAction", "reviewAt"]);
            let mut authorities = Vec::new();
            let sources = self.sources();
            for target in rows(&statement["targets"]) {
                let id = text(&target["sessionId"]);
                let worker = sources.model.feed_session(id)?;
                if worker["kind"] == "orchestrator" || !["thread.read", "thread.enqueue"].iter().all(|cap| Agents::feed_allows(&binding, cap, None, &worker["cwd"])) {
                    return Err(RpcError::new("CAPABILITY_DENIED", "Wait target is outside the worker grant"));
                }
                let version = sources
                    .model
                    .feed_held(&binding, id)?
                    .ok_or_else(|| RpcError::new("OWNERSHIP_LOST", "Wait target is not currently controlled by this orchestrator"))?;
                authorities.push(json!({"sessionId":id,"leaseVersion":version,"cwd":worker["cwd"]}));
            }
            let at = self.now();
            let actor_ledger = self.ledger(actor)?;
            let mut next = json!({
                "schemaVersion":1,"controllerId":cid,"actorSessionId":actor,"bindingKey":binding["key"],
                "epoch":self.clock.id(),"armMutationId":p["mutationId"],"armRequestHash":hash,"statement":statement,
                "authorities":authorities,"status":"armed","recovery":"ready","armedAt":at,"updatedAt":at,
                "actorTurnFloor":num(&actor_ledger["completedTurns"]),"snapshotId":digest(&json!({}))?,
                "coverage":{"captured":capture::inherited(old,&statement,"captured"),"evaluated":[],"noticed":[],"submitted":[],
                    "consumed":capture::inherited(old,&statement,"consumed")},"gaps":[],"readSequence":0,"receipts":[]
            });
            extend(&mut next, old, &["lastWake"]);
            next = self.refresh(&next)?;
            self.revalidate(&binding, "thread.enqueue")?;
            for a in &authorities {
                if self.sources().model.feed_held(&binding, text(&a["sessionId"]))? != a["leaseVersion"].as_u64() {
                    return Err(RpcError::new("OWNERSHIP_LOST", "Wait target changed authority during arm"));
                }
            }
            Ok(next)
        })?;
        let latest = self.reconcile(&cid, record["epoch"].as_str())?;
        if latest["epoch"] != record["epoch"] {
            return Err(stale());
        }
        self.announce(&cid);
        Ok(latest)
    }

    pub(super) fn cancel(&self, p: &Value) -> MethodResult {
        let binding = self.require(text(&p["actorSessionId"]), "thread.enqueue")?;
        let cid = Agents::feed_controller(&binding);
        let next = self.update(&cid, |current| {
            self.revalidate(&binding, "thread.enqueue")?;
            let r = require_epoch(current, &binding, text(&p["epoch"]))?;
            Ok(if r["status"] == "cancelled" {
                r.clone()
            } else {
                self.cancelled(r, text(&p["reason"]))
            })
        })?;
        self.announce(&cid);
        Ok(next)
    }

    pub fn binding_changed(&self, b: &Value, removed: bool) -> MethodResult {
        self.serialized(|| {
            let cid = Agents::feed_controller(b);
            if !removed && b["kind"] == "resident" {
                let r = self.reconcile(&cid, None)?;
                if !r.is_null() {
                    self.announce(&cid);
                }
                return Ok(r);
            }
            let result = self.update(&cid, |current| {
                let Some(r) = current else {
                    return Ok(Value::Null);
                };
                if r["status"] == "armed" && (r["actorSessionId"] == b["sessionId"]) == removed {
                    return Ok(self.cancelled(
                        r,
                        if removed {
                            "Orchestrator binding reset"
                        } else {
                            "Orchestrator binding replaced"
                        },
                    ));
                }
                Ok(r.clone())
            })?;
            if !result.is_null() {
                self.announce(&cid);
            }
            Ok(result)
        })
    }

    pub(super) fn reconcile(&self, cid: &str, epoch: Option<&str>) -> MethodResult {
        self.update(cid, |current| {
            let Some(r) = current else {
                return Ok(Value::Null);
            };
            if r["status"] != "armed" || epoch.is_some_and(|e| r["epoch"] != e) {
                return Ok(r.clone());
            }
            self.refresh(r)
        })
    }

    pub(super) fn refresh(&self, r: &Value) -> MethodResult {
        let actor = text(&r["actorSessionId"]);
        let cancelled = || -> Result<bool> {
            Ok(rows(&self.ledger(actor)?["turns"]).iter().any(|t| {
                num(&t["data"]["turnNumber"]) > num(&r["actorTurnFloor"])
                    && t["data"]["outcome"] == "cancelled"
            }))
        };
        let reason = "Orchestrator turn cancelled after arming";
        if self.predecessor(r)? {
            if cancelled()? {
                // successionWait preserves historical wake evidence, including
                // its hold reason, even when the actor cancelled after arming.
                let at = self.now();
                let mut next = r.clone();
                remove(&mut next, &["pendingIntent"]);
                next["status"] = json!("cancelled");
                next["cancelledAt"] = json!(at);
                next["updatedAt"] = json!(at);
                next["cancelReason"] = json!(reason);
                return Ok(next);
            }
            let mut next = r.clone();
            next["recovery"] = json!("held-missing-process");
            return Ok(next);
        }
        let binding = || {
            self.shared
                .bindings
                .lock()
                .find_by_session_id(actor)
                .map_err(store_error)
                .map(|b| {
                    b.filter(|b| {
                        b["key"] == r["bindingKey"]
                            && Agents::feed_controller(b) == r["controllerId"]
                    })
                })
        };
        let Some(b) = binding()? else {
            return Ok(self.cancelled(r, "Orchestrator binding unavailable or replaced"));
        };
        let recovery = match self.sources().model.feed_session(actor) {
            Ok(a)
                if self.runtime.stopping(actor)
                    || a["executionState"] == "cancelled"
                        && a["attentionState"] != "interrupted" =>
            {
                return Ok(self.cancelled(r, "Orchestrator stopped or cancelled"));
            }
            Ok(a) if a["exitCode"].is_null() && a["attentionState"] != "interrupted" => "ready",
            Ok(_) => "held-missing-process",
            Err(e) if e.code == "SESSION_NOT_FOUND" => "held-missing-process",
            Err(e) => return Err(e),
        };
        let authority = |b: &Value| -> Result<bool> {
            if !allowed(b, "thread.read") || !allowed(b, "thread.enqueue") {
                return Ok(false);
            }
            match self.readable(b, r) {
                Err(e) if e.code == "CAPABILITY_DENIED" => Ok(false),
                result => result.map(|_| true),
            }
        };
        if !authority(&b)? {
            return Ok(self.cancelled(r, "Orchestrator source authority lost"));
        }
        if cancelled()? {
            return Ok(self.cancelled(r, reason));
        }
        let snap = self.capture(r, &b, 1200)?;
        let Some(fresh) = binding()? else {
            return Ok(self.cancelled(r, "Orchestrator binding changed during capture"));
        };
        if !authority(&fresh)? {
            return Ok(self.cancelled(r, "Orchestrator source authority lost"));
        }
        let mut next = r.clone();
        if r["snapshotId"] != snap["snapshotId"] || r["recovery"] != recovery {
            next["recovery"] = json!(recovery);
            extend(&mut next, &snap, &["snapshotId", "gaps"]);
            next["coverage"]["captured"] = snap["captured"].clone();
            next["updatedAt"] = json!(self.now());
        }
        Ok(next)
    }

    pub(super) fn read_page(
        &self,
        actor: &str,
        epoch: &str,
        ids: Vec<Value>,
        limit: usize,
    ) -> MethodResult {
        let b = self.require(actor, "thread.read")?;
        let cid = Agents::feed_controller(&b);
        self.reconcile(&cid, Some(epoch))?;
        let mut page = Value::Null;
        self.update(&cid, |current| {
            let r = self.active(current, &b, epoch)?;
            let snap = self.capture(r, &b, limit)?;
            self.revalidate(&b, "thread.read")?;
            self.readable(&b, r)?;
            let id = self.clock.id();
            page = json!({"epoch":epoch,"receiptId":id,"snapshotId":snap["snapshotId"],"statement":r["statement"],
                "recovery":r["recovery"],"captured":snap["captured"],"consumed":r["coverage"]["consumed"],
                "workers":snap["workers"],"gaps":snap["gaps"]});
            extend(&mut page, r, &["decision", "pendingIntent", "lastWake"]);
            let mut next = r.clone();
            extend(&mut next, &snap, &["snapshotId", "gaps"]);
            next["coverage"]["captured"] = snap["captured"].clone();
            next["updatedAt"] = json!(self.now());
            let seq = num(&r["readSequence"]) + 1;
            next["readSequence"] = json!(seq);
            let mut receipts = rows(&r["receipts"]).to_vec();
            receipts.push(json!({"id":id,"epoch":epoch,"sequence":seq,"coverage":snap["received"],"notificationIds":ids,"createdAt":self.now()}));
            if receipts.len() > 8 {
                receipts.remove(0);
            }
            next["receipts"] = Value::Array(receipts);
            Ok(next)
        })?;
        let current = records::get(self.root(), &cid).map_err(store_error)?;
        self.active(current.as_ref(), &b, epoch)?;
        self.announce(&cid);
        Ok(page)
    }

    pub(super) fn acknowledge(&self, actor: &str, epoch: &str, id: &str) -> Result<Vec<Value>> {
        let b = self.require(actor, "thread.read")?;
        let cid = Agents::feed_controller(&b);
        let mut ids = Vec::new();
        self.update(&cid, |current| {
            let r = self.active(current, &b, epoch)?;
            let receipts = rows(&r["receipts"]);
            let index = receipts
                .iter()
                .position(|v| v["id"] == id)
                .ok_or_else(|| RpcError::new("STALE_ATTENTION_RECEIPT", "Read receipt is unknown or no longer retained; read again"))?;
            let receipt = &receipts[index];
            ids = rows(&receipt["notificationIds"]).to_vec();
            if receipt.get("acknowledgedAt").is_some() {
                return Ok(r.clone());
            }
            let mut next = r.clone();
            let at = self.now();
            let newer = num(&receipt["sequence"]) > num(&r["consumption"]["sequence"]);
            next["updatedAt"] = json!(at);
            next["coverage"]["consumed"] = capture::merge(&r["coverage"]["consumed"], &receipt["coverage"], newer);
            next["receipts"][index]["acknowledgedAt"] = json!(at);
            if newer {
                next["consumption"] = json!({"receiptId":id,"sequence":receipt["sequence"],"coverage":receipt["coverage"],"at":at});
            }
            Ok(next)
        })?;
        self.announce(&cid);
        Ok(ids)
    }
}
