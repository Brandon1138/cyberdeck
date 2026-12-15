//! Durable, idempotent scheduling tick. Only the timer and provider are external.
use super::*;

fn covers(seen: &Value, requested: &Value, truth: bool) -> bool {
    rows(requested).iter().all(|p| {
        capture::find(seen, text(&p["sessionId"])).is_some_and(|s| {
            num(&s["eventOrdinal"]) >= num(&p["eventOrdinal"])
                && num(&s["completionTurn"]) >= num(&p["completionTurn"])
                && (!truth || s["truthKey"] == p["truthKey"])
        })
    })
}

fn decision(r: &Value, s: &Value, due: bool) -> (&'static str, &'static str) {
    if due {
        return ("FALLBACK_WAKE", "review-deadline");
    }
    let captured = &r["coverage"]["captured"];
    if covers(&r["coverage"]["consumed"], captured, true) {
        return ("DO_NOT_WAKE", "sources-consumed");
    }
    if !rows(&s["gaps"]).is_empty() {
        return ("FALLBACK_WAKE", "source-or-supervision-gap");
    }
    let signal = |key: &str| rows(&s["signals"]).iter().any(|v| v[key] == true);
    if signal("intervention") {
        return ("FALLBACK_WAKE", "explicit-intervention");
    }
    if signal("backlog") {
        return ("FALLBACK_WAKE", "unresolved-backlog");
    }
    let stopped = rows(&s["workers"]).iter().all(|w| {
        let t = &w["truth"];
        let done = capture::find(captured, text(&w["sessionId"]))
            .is_some_and(|p| num(&p["completionTurn"]) >= num(&w["completionTarget"]));
        done || w.get("completion").is_some()
            || !t.is_null()
                && !matches!(
                    text(&t["state"]),
                    "working" | "starting" | "stalled" | "unknown"
                )
                && !(t["state"] == "idle" && num(&t["pendingInstructions"]) > 0)
    });
    if stopped {
        return ("FALLBACK_WAKE", "awaited-group-stopped");
    }
    if signal("blocked") {
        return ("WAKE", "blocked-report");
    }
    ("DO_NOT_WAKE", "group-can-progress")
}

pub(super) fn stable_id(seed: &str) -> String {
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&Sha256::digest(jsjson::node_utf8(seed).as_bytes())[..16]);
    bytes[6] = 0x40 | (bytes[6] & 0xf);
    bytes[8] = 0x80 | (bytes[8] & 0xf);
    uuid::Uuid::from_bytes(bytes).to_string()
}

impl Feed {
    pub fn schedule(&self, cid: &str) -> Result<()> {
        self.serialized(|| self.tick(cid, &self.inbox()?))
    }

    fn scheduling_update(
        &self,
        cid: &str,
        mut change: impl FnMut(&mut Value) -> Result<()>,
    ) -> MethodResult {
        self.update(cid, |current| {
            let Some(r) = current else {
                return Ok(Value::Null);
            };
            if r["status"] != "armed" {
                return Ok(r.clone());
            }
            let mut next = self.refresh(r)?;
            if next["status"] == "armed" && !self.predecessor(&next)? {
                change(&mut next)?;
            }
            Ok(next)
        })
    }

    fn bank(&self, cid: &str) -> MethodResult {
        self.scheduling_update(cid, |r| {
            if r.get("pendingIntent").is_some() {
                return Ok(());
            }
            let Some(owner) = self.sources().model.feed_owner(cid)? else { return Ok(()) };
            let snapshot = self.capture(r, &owner, 1200)?;
            extend(r, &snapshot, &["snapshotId", "gaps"]);
            r["coverage"]["captured"] = snapshot["captured"].clone();
            let at = self.now();
            let due = r["statement"].get("reviewAt").is_some() && r.get("reviewNotifiedAt").is_none() && millis(&json!(at)) >= millis(&r["statement"]["reviewAt"]);
            let input = digest(&json!({"snapshotId":r["snapshotId"],"consumed":r["coverage"]["consumed"],"reviewDue":due}))?;
            if r["decision"]["inputId"] == input {
                return Ok(());
            }
            let (outcome, reason) = decision(r, &snapshot, due);
            let coverage = &snapshot["captured"];
            r["updatedAt"] = json!(at);
            r["coverage"]["evaluated"] = coverage.clone();
            r["decision"] = json!({"snapshotId":r["snapshotId"],"inputId":input,"outcome":outcome,"reason":reason,"coverage":coverage,"at":at});
            if outcome != "DO_NOT_WAKE" {
                let epoch = text(&r["epoch"]).to_owned();
                let id = stable_id(&format!("attention:{cid}:{epoch}:{input}"));
                if due {
                    r["reviewNotifiedAt"] = json!(at)
                }
                r["pendingIntent"] = json!({"epoch":epoch,"messageId":id,"coverage":coverage,"createdAt":at,"readSequenceFloor":r["readSequence"]});
                r["lastWake"] = json!({"epoch":epoch,"messageId":id,"intendedAt":at});
            }
            Ok(())
        })
    }

    pub(super) fn tick(&self, cid: &str, inbox: &Inbox) -> Result<()> {
        let mut r = self.reconcile(cid, None)?;
        if r.is_null() {
            return Ok(());
        }
        let review = r["statement"].get("reviewAt").map(millis).filter(|at| {
            r["status"] == "armed"
                && r.get("reviewNotifiedAt").is_none()
                && *at > millis(&json!(self.now()))
        });
        self.set_deadline(cid, review);
        let mut store = InstructionStore::new(self.root());
        let actor = text(&r["actorSessionId"]).to_owned();
        let instructions = self.mailbox(&actor)?;
        for row in &instructions {
            if row["wake"]["controllerId"] == cid
                && (r["status"] != "armed"
                    || row["wake"]["attentionEpoch"] != r["epoch"]
                    || row["messageId"] != r["pendingIntent"]["messageId"])
            {
                self.withdraw_wake(&mut store, row.clone())?;
            }
        }
        if r["status"] != "armed" || self.predecessor(&r)? {
            return Ok(());
        }
        if let Some(intent) = r.get("pendingIntent") {
            let receipt = &r["consumption"];
            if receipt.is_null()
                || !covers(
                    &r["coverage"]["consumed"],
                    &intent["coverage"],
                    num(&receipt["sequence"]) <= num(&intent["readSequenceFloor"]),
                )
            {
                return self.drive_intent(&r, inbox, &instructions, false);
            }
            if let Some(row) = instructions
                .iter()
                .find(|i| i["messageId"] == intent["messageId"])
            {
                self.withdraw_wake(&mut store, row.clone())?;
            }
            r = self.scheduling_update(cid, |current| {
                if current["pendingIntent"]["messageId"] == intent["messageId"] {
                    remove(current, &["pendingIntent"]);
                    current["updatedAt"] = json!(self.now());
                    if current["statement"].get("reviewAt").is_some()
                        && millis(&receipt["at"]) >= millis(&current["statement"]["reviewAt"])
                    {
                        current["reviewNotifiedAt"] = receipt["at"].clone();
                    }
                    if current.get("lastWake").is_some() {
                        current["lastWake"]["consumedAt"] = receipt["at"].clone();
                    }
                }
                Ok(())
            })?;
        }
        if r["status"] != "armed" {
            return Ok(());
        }
        if let Some(previous) = instructions
            .iter()
            .find(|i| i["messageId"] == r["lastWake"]["messageId"])
        {
            self.evidence(cid, previous)?;
        }
        let banked = self.bank(cid)?;
        if banked["status"] == "armed" && banked.get("pendingIntent").is_some() {
            self.drive_intent(&banked, inbox, &instructions, true)?;
        }
        Ok(())
    }

    fn drive_intent(
        &self,
        r: &Value,
        inbox: &Inbox,
        instructions: &[Value],
        banked: bool,
    ) -> Result<()> {
        let cid = text(&r["controllerId"]);
        let actor = text(&r["actorSessionId"]);
        let message = &r["pendingIntent"]["messageId"];
        let epoch = text(&r["epoch"]);
        let policy = inbox.policy(cid);
        let hold = |reason: &str| -> Result<()> {
            self.scheduling_update(cid, |current| {
                if current["lastWake"]["messageId"] == *message {
                    current["lastWake"]["holdReason"] = json!(reason)
                }
                Ok(())
            })?;
            Ok(())
        };
        if !banked && policy["wake"] == "off" {
            return hold("notification-wake-off");
        }
        if r["recovery"] != "ready" {
            return hold("attention-missing-process");
        }
        if policy["wake"] == "off" {
            return hold("notification-wake-off");
        }
        let row = if let Some(row) = instructions.iter().find(|i| i["messageId"] == *message) {
            if matches!(text(&row["status"]), "accepted" | "queued") {
                self.flush_instructions(actor)?;
                let Some(fresh) = InstructionStore::new(self.root())
                    .get(text(&row["id"]))
                    .map_err(internal)?
                else {
                    return Ok(());
                };
                fresh
            } else {
                if row["status"] == "rendered"
                    && r["lastWake"]["holdReason"] == "notification-wake-off"
                {
                    self.runtime.verify(actor, text(&row["id"]));
                    self.flush_instructions(actor)?;
                }
                row.clone()
            }
        } else {
            let cutoff = millis(&json!(self.now())) - 3_600_000;
            let mut recent = instructions
                .iter()
                .filter(|i| i["submissionKind"] == "wake" && i["wake"]["controllerId"] == cid)
                .map(|i| millis(&i["createdAt"]))
                .filter(|&t| t > cutoff)
                .collect::<Vec<_>>();
            let max = num(&policy["maxWakesPerHour"]) as usize;
            if recent.len() >= max {
                if max > 0 {
                    recent.sort_unstable();
                    self.set_deadline(cid, Some(recent[recent.len() - max] + 3_600_000));
                }
                return hold("notification-wake-budget");
            }
            let ids: Vec<_> = inbox
                .list_pending(cid, 0, 50, None, None)
                .iter()
                .map(|n| n["id"].clone())
                .collect();
            let body = format!(
                "[cyberdeck attention] Wait epoch {epoch} has outstanding developments. Read cyberdeck_notifications_read with attentionEpoch=\"{epoch}\". {}. Acknowledge only the exact attentionReceiptId you actually process, then explicitly re-arm when waiting again.",
                text(&r["statement"]["nextAction"])
            );
            self.enqueue_broker(&json!({"actorSessionId":actor,"targetSessionId":actor,"messageId":message,"message":body,
                "submissionKind":"wake","wake":{"controllerId":cid,"attentionEpoch":epoch,"cursor":inbox.head_cursor(cid),"notificationIds":ids}}))?
        };
        self.evidence(cid, &row)
    }

    fn evidence(&self, cid: &str, row: &Value) -> Result<()> {
        self.scheduling_update(cid, |current| {
            if current["lastWake"]["messageId"] != row["messageId"] {
                return Ok(());
            }
            let reached = instructions::reached(text(&row["status"]));
            let initiated = matches!(text(&row["status"]), "acknowledged" | "completed");
            let sources = self.sources();
            let truth = self.observed_truth(
                sources
                    .model
                    .feed_session(text(&current["actorSessionId"]))?,
            )?;
            let w = &mut current["lastWake"];
            remove(w, &["holdReason"]);
            w["instructionId"] = row["id"].clone();
            w["scheduledAt"] = row["createdAt"].clone();
            extend(
                w,
                row,
                &["renderedAt", "submittedAt", "expectedTurn", "holdReason"],
            );
            if initiated && w.get("initiatedAt").is_none() {
                w["initiatedAt"] = row["updatedAt"].clone()
            }
            if row["status"] == "completed" && w.get("progressAt").is_none() {
                w["progressAt"] = row.get("completedAt").unwrap_or(&row["updatedAt"]).clone()
            }
            if !reached && truth["terminal"] == true {
                w["holdReason"] = json!(format!("attention-provider-{}", text(&truth["state"])))
            }
            if w.get("consumedAt").is_some()
                && w.get("progressAt").is_some()
                && truth["state"] == "idle"
                && w.get("dormantAt").is_none()
            {
                w["dormantAt"] = json!(self.now());
            }
            if current["pendingIntent"]["messageId"] == row["messageId"] {
                current["pendingIntent"]["instructionId"] = row["id"].clone();
                let coverage = current["pendingIntent"]["coverage"].clone();
                current["coverage"]["scheduled"] = coverage.clone();
                if row.get("renderedAt").is_some() {
                    current["coverage"]["rendered"] = coverage.clone();
                    current["coverage"]["noticed"] = coverage.clone();
                }
                if reached {
                    current["coverage"]["submitted"] = coverage.clone()
                }
                if initiated {
                    current["coverage"]["initiated"] = coverage
                }
            }
            Ok(())
        })?;
        Ok(())
    }
}
