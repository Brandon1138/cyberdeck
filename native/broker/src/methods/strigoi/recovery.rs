use super::{
    lifecycle::{Next, Step},
    *,
};
use crate::{
    projection::agents::AgentsView,
    store::{attention, workflows::WorkflowStore},
};
use indexmap::{IndexMap, IndexSet};

fn target(r: &Value) -> &str {
    array(&r["continuations"]).last().map_or_else(
        || text(&r["targetSessionId"]),
        |last| text(&last["effectiveTargetSessionId"]),
    )
}
fn live(r: &Value) -> bool {
    !matches!(
        text(&r["status"]),
        "completed" | "cancelled" | "undelivered"
    )
}
fn involved(r: &Value, pins: &IndexSet<String>) -> bool {
    r.get("logicalRecipient").is_some()
        || pins.contains(text(&r["actorSessionId"]))
        || pins.contains(text(&r["targetSessionId"]))
}
impl Control {
    fn unsettled(&self) -> Result<Vec<Value>> {
        self.mailbox().lock().list_unsettled().map_err(store_error)
    }
    pub(super) fn resident_delivery_pending(&self, id: &str) -> Result<bool> {
        Ok(self
            .unsettled()?
            .iter()
            .any(|r| live(r) && (r.get("logicalRecipient").is_some() || target(r) == id)))
    }
    fn observe_pending(&self, pins: &IndexSet<String>) -> Result<()> {
        let feed = self.feed()?;
        let rows = self.unsettled()?;
        self.lifecycle.watch_targets(
            rows.iter()
                .filter(|r| {
                    r.get("logicalRecipient").is_none() && pins.contains(text(&r["actorSessionId"]))
                })
                .map(|r| target(r).to_owned())
                .collect(),
        );
        for r in rows {
            if r.get("logicalRecipient").is_some() || pins.contains(text(&r["actorSessionId"])) {
                feed.revise_instruction(text(&r["id"]), |row| {
                    if !live(row) {
                        return Ok(false);
                    }
                    let Some(update) = self.store.observe_instruction(row).map_err(store_error)?
                    else {
                        return Ok(false);
                    };
                    if !matches!(text(&row["status"]), "accepted" | "queued")
                        && !matches!(text(&update["status"]), "completed" | "cancelled")
                    {
                        return Ok(false);
                    }
                    if let Value::Object(fields) = update {
                        for (k, v) in fields {
                            row[k] = v
                        }
                    }
                    Ok(true)
                })?;
            }
        }
        Ok(())
    }
    pub(super) fn flush_resident(&self) -> Result<()> {
        let s = self.read()?;
        let Some(id) = s["activeBinding"]["sessionId"].as_str() else {
            return Ok(());
        };
        if s["desired"] != "enabled" || !terminal(&s["transition"]) || s.get("hold").is_some() {
            return Ok(());
        }
        let pins = self.store.pins().map_err(store_error)?;
        self.observe_pending(&pins)?;
        let mut targets = IndexSet::from([id.to_owned()]);
        for r in self.unsettled()? {
            if matches!(text(&r["status"]), "accepted" | "queued") && involved(&r, &pins) {
                targets.insert(target(&r).to_owned());
            }
        }
        let feed = self.feed()?;
        for target in targets {
            feed.flush_instructions(&target)?;
        }
        Ok(())
    }
    fn workflow_holds(&self, archived: &IndexSet<String>) -> Result<Vec<Value>> {
        let store = WorkflowStore::new(&self.shared.ctx.state_dir, Default::default());
        let runs = store.runs().map_err(store_error)?;
        let mut messages = IndexMap::<String, Vec<Value>>::new();
        if runs.values().any(|r| r["status"] == "active") {
            store
                .visit_messages(|m| {
                    let id = text(&m["runId"]);
                    if runs.get(id).is_some_and(|r| r["status"] == "active") {
                        messages.entry(id.into()).or_default().push(m)
                    }
                    Ok(())
                })
                .map_err(store_error)?;
        }
        let mut holds = vec![];
        for id in runs.keys() {
            let Some(rows) = messages.get(id) else {
                continue;
            };
            let replies: HashSet<_> = rows
                .iter()
                .filter_map(|m| Some((m["causationId"].as_str()?, text(&m["fromSessionId"]))))
                .collect();
            for row in rows {
                let target = text(&row["toSessionId"]);
                let msg = text(&row["messageId"]);
                if archived.contains(target) && !replies.contains(&(msg, target)) {
                    holds.push(json!({"code":"STRIGOI_WORKFLOW_CONTINUATION_REQUIRED",
                        "detail":format!("Run {id}, message {msg} requires a reply by archived session {target}. Retain this run and message; explicitly continue or replace the obligation with existing workflow create/send/cancel operations. No reply or participant was migrated."),
                        "sourceIds":[id,msg,target]}));
                }
            }
        }
        Ok(holds)
    }
    pub(super) fn needs_adoption(&self, s: &Value) -> Result<bool> {
        let mut pins = self.store.pins().map_err(store_error)?;
        self.observe_pending(&pins)?;
        if self
            .unsettled()?
            .iter()
            .any(|r| live(r) && involved(r, &pins))
        {
            return Ok(true);
        }
        pins.shift_remove(text(&s["activeBinding"]["sessionId"]));
        if !self.workflow_holds(&pins)?.is_empty() {
            return Ok(true);
        }
        let controller = AgentsView::feed_controller(&s["activeBinding"]);
        let subjects = self
            .shared
            .coordination
            .locked(&self.shared.ctx.state_dir, &self.shared, |journal| {
                Ok(journal
                    .state()
                    .subjects
                    .values()
                    .filter(|r| r["lease"]["controller"]["controllerId"] == controller)
                    .cloned()
                    .collect::<Vec<_>>())
            })
            .map_err(internal)?;
        let demand = self
            .store
            .demand_evidence(&identity(s), &controller, &subjects, |id| {
                let ledger = self.shared.transcript.lock().read_completion_ledger(id)?;
                Ok(num(&ledger["canonicalTurns"]))
            })
            .map_err(store_error)?;
        Ok(!demand.is_empty())
    }
    fn inventory(&self, packet: &Value) -> Result<(Vec<Value>, Vec<Value>)> {
        let mut groups = IndexMap::<String, Vec<Value>>::new();
        self.store
            .visit_packet(packet, |_, rows| {
                for mut r in array(&rows).iter().cloned() {
                    if r["kind"] == "attention"
                        || r["kind"] == "worker-event" && text(&r["id"]).starts_with("ownership:")
                    {
                        let key = jsjson::stringify(&json!([
                            r["kind"],
                            r["id"],
                            r["revision"],
                            r["sha256"]
                        ]))?;
                        remove(&mut r, "text");
                        groups.entry(key).or_default().push(r);
                    }
                }
                Ok(())
            })
            .map_err(store_error)?;
        let mut workers = IndexMap::<String, Value>::new();
        let mut waits = vec![];
        for parts in groups.values_mut() {
            let body = self.store.original(parts).map_err(store_error)?;
            let attention = parts[0]["kind"] == "attention";
            let raw = jsjson::document(&body).map_err(internal)?;
            let row = crate::store::strigoi::sealed_record(attention, &raw).map_err(store_error)?;
            if attention {
                waits.push(row);
                continue;
            }
            let id = text(&row["subjectId"]);
            if parts[0]["id"] != format!("ownership:{id}") {
                return Err(internal("STRIGOI_OWNERSHIP_SOURCE_MISMATCH"));
            }
            let newer = workers.get(id).is_none_or(|old| {
                (num(&row["lease"]["version"]), text(&row["updatedAt"]))
                    > (num(&old["lease"]["version"]), text(&old["updatedAt"]))
            });
            if newer {
                workers.insert(id.into(), row);
            }
        }
        Ok((
            workers
                .into_values()
                .filter(|r| {
                    r["subjectKind"] == "worker"
                        && r["lease"]["state"] != "released"
                        && r["lifecycle"] != "done"
                })
                .collect(),
            waits,
        ))
    }
    pub(super) fn participants(&self, s: &Value, epoch: u64) -> Result<Vec<Value>> {
        let t = &s["transition"];
        let who = &t["successor"];
        let validate = || {
            let fresh = self.read()?;
            if !self.permits(epoch)
                || fresh["desired"] != "enabled"
                || identity(&fresh) != *who
                || fresh["transition"]["successor"] != *who
                || fresh["transition"]["phase"] != "reconciling"
                || fresh["transition"]["id"] != t["id"]
                || fresh["transition"]["packet"] != t["packet"]
                || !self.successor_available(who)?
            {
                return Err(internal("STRIGOI_STALE_RECOVERY"));
            }
            Ok(())
        };
        validate()?;
        let ancestors = lineage(s)?;
        let (workers, waits) = self.inventory(&t["packet"])?;
        validate()?;
        let mut holds = self
            .registry()?
            .recover_workers(self, who, &workers, &validate)?;
        validate()?;
        for w in waits {
            if ancestors.contains(text(&w["actorSessionId"]))
                && w["status"] == "armed"
                && attention::get(&self.shared.ctx.state_dir, text(&w["controllerId"]))
                    .map_err(store_error)?
                    .is_none()
            {
                holds.push(json!({"code":"attention-evidence-missing","detail":"Captured armed wait has no current durable record; refusing to infer cancellation or consumption.","sourceIds":[w["epoch"]]}));
                return Ok(holds);
            }
        }
        // Only a completed native adoption can reach this point. Worker recovery
        // precedes attention recovery, which itself checks the current lineage.
        let feed = self.feed()?;
        let previous = text(&t["predecessor"]["sessionId"]);
        validate()?;
        if let Err(e) = feed.resume_for_successor(previous, who, text(&t["id"])) {
            if !matches!(e.code.as_str(), "CAPABILITY_DENIED" | "OWNERSHIP_LOST") {
                return Err(e);
            }
            holds.push(json!({"code":"attention-authority-changed","detail":format!("Error: {}",e.message),"sourceIds":[previous]}));
        }
        validate()?;
        let mut pins = self.store.pins().map_err(store_error)?;
        self.observe_pending(&pins)?;
        for r in self.unsettled()? {
            if r.get("logicalRecipient").is_none() && !pins.contains(text(&r["actorSessionId"])) {
                continue;
            }
            feed.revise_instruction(text(&r["id"]), |row| {
                if !live(row) {
                    return Ok(false);
                }
                self.store.with_authority(|| {
                    validate()?;
                    self.continue_instruction(row, who, &pins, &mut holds)
                })
            })?;
        }
        validate()?;
        pins.shift_remove(text(&who["sessionId"]));
        holds.extend(self.workflow_holds(&pins)?);
        Ok(holds)
    }
    fn continue_instruction(
        &self,
        r: &mut Value,
        who: &Value,
        pins: &IndexSet<String>,
        holds: &mut Vec<Value>,
    ) -> Result<bool> {
        let id = text(&r["id"]);
        let message = text(&r["messageId"]);
        if r["status"] == "rendered"
            || r.get("deliveryAttemptAt").is_some()
            || r["submissionAttempt"]["outcome"] == "unknown"
        {
            holds.push(json!({"code":"STRIGOI_INSTRUCTION_OUTCOME_UNRESOLVED","detail":"Prior submission lacks a confirmed terminal receipt; observe it without retyping.","sourceIds":[id,message]}));
            return Ok(false);
        }
        if !matches!(text(&r["status"]), "accepted" | "queued")
            || r.get("renderedAt").is_some()
            || r["launch"] == true
        {
            return Ok(false);
        }
        if let Some(run) = r["workflowRunId"].as_str() {
            holds.push(json!({"code":"STRIGOI_WORKFLOW_CONTINUATION_REQUIRED","detail":format!("Run {run}, message {message}, instruction {id} remains session-bound. Explicitly continue or replace through workflow create/send/cancel; no participant or reply was migrated."),"sourceIds":[run,message,id]}));
            return Ok(false);
        }
        if r["submissionKind"] == "wake" {
            return Ok(false);
        }
        let s = self.read()?;
        let actor = text(&who["sessionId"]);
        let dest = if r.get("logicalRecipient").is_some() {
            actor
        } else {
            text(&r["targetSessionId"])
        };
        let b = &s["activeBinding"];
        let authorized = (|| {
            if dest != actor && pins.contains(dest) {
                return Err(code("STRIGOI_STALE_TARGET"));
            }
            let target = self
                .record(dest)?
                .ok_or_else(|| code("SESSION_NOT_FOUND"))?;
            if !AgentsView::feed_allows(b, "thread.enqueue", None, &target["cwd"]) {
                return Err(code("CAPABILITY_DENIED"));
            }
            if dest != actor && target["kind"] != "orchestrator" {
                self.feed()?.custody.lock().authorize_instruction(
                    &self.shared,
                    &AgentsView::feed_controller(b),
                    dest,
                    &self.env.now(),
                )?;
            }
            Ok(())
        })();
        if let Err(e) = authorized {
            if !matches!(
                e.code.as_str(),
                "CAPABILITY_DENIED" | "OWNERSHIP_LOST" | "STRIGOI_STALE_TARGET"
            ) {
                return Err(e);
            }
            holds.push(json!({"code":e.code,"detail":format!("Instruction {id} cannot continue under current authority."),"sourceIds":[id,message]}));
            return Ok(false);
        }
        let prior = array(&r["continuations"])
            .last()
            .map_or(&r["actorSessionId"], |c| &c["effectiveActorSessionId"]);
        if *prior == actor && target(r) == dest {
            return Ok(false);
        }
        let mut receipt = json!({"instructionId":id,"originalActorSessionId":r["actorSessionId"],"originalTargetSessionId":r["targetSessionId"],
            "effectiveActorSessionId":actor,"effectiveTargetSessionId":dest,"transitionId":s["transition"]["id"],"incarnation":who["incarnation"],"generation":who["generation"],"at":self.env.now()});
        if let Some(sender) = r.get("senderSessionId") {
            receipt["effectiveSenderSessionId"] = if *sender == r["actorSessionId"] {
                actor.into()
            } else {
                sender.clone()
            }
        }
        append(r, "continuations", receipt);
        Ok(true)
    }
    pub(super) fn reconcile(&self, s: &Value, epoch: u64) -> Step {
        let t = &s["transition"];
        let who = &t["successor"];
        let receipt = format!("adopt:{}", text(&t["adoptionTurn"]["id"]));
        let automatic = t["adoptionTurn"]["outcome"] == "completed"
            && array(&s["continuityReceipts"]).iter().any(|r| {
                r["mutationId"] == receipt
                    && r["adoption"]["identity"] == *who
                    && r["packet"] == t["packet"]
            });
        if !automatic && !self.confirm_foreground(s)? {
            return self.hold(
                s,
                epoch,
                "adoption-invalid",
                "Completed provider turn is not a valid packet adoption receipt.",
            );
        }
        let holds =
            match self.wait_for_recovery(s, epoch) {
                Ok(Some(holds)) => holds,
                Ok(None) => return self.hold(
                    s,
                    epoch,
                    "reconciliation-outcome-unresolved",
                    "120-second reconciliation elapsed; the existing invocation remains in flight.",
                ),
                Err(e) => {
                    return self.hold(
                        s,
                        epoch,
                        "reconciliation-outcome-unresolved",
                        &format!(
                            "Participant failed with unresolved effects: Error: {}",
                            e.message
                        ),
                    );
                }
            };
        if let Some(hold) = holds
            .iter()
            .find(|h| h["code"] != "STRIGOI_WORKFLOW_CONTINUATION_REQUIRED")
        {
            if s["hold"] != *hold {
                self.update(s, epoch, |n| n["hold"] = hold.clone())?;
            }
            return Ok(Next::Wait);
        }
        if !self.successor_available(who)? {
            return self.hold(
                s,
                epoch,
                "successor-unavailable",
                "The committed successor is unavailable; do not create another adoption chain.",
            );
        }
        self.update(s, epoch, |n| {
            self.phase(n, "complete");
            n["continuationHolds"] = Value::Array(holds);
        })
    }
}

// Validate the complete supersession chain before invoking either participant.
pub(super) fn lineage(s: &Value) -> Result<HashSet<&str>> {
    let mut ancestors = HashSet::new();
    let mut link = &s["transition"];
    let mut visited = HashSet::from([text(&link["id"])]);
    loop {
        ancestors.insert(text(&link["predecessor"]["sessionId"]));
        let mut parents = array(&s["successionHistory"])
            .iter()
            .filter(|p| p["supersededBy"] == link["id"]);
        let Some(prior) = parents.next() else {
            return Ok(ancestors);
        };
        if parents.next().is_some()
            || !visited.insert(text(&prior["id"]))
            || prior["predecessor"].is_null()
            || prior["successor"].is_null()
            || prior["successor"] != link["predecessor"]
            || !matches!(
                text(&prior["phase"]),
                "committed" | "adopting" | "reconciling"
            )
            || link["reason"] != "runtime-recovery"
            || link["recovery"] != true
        {
            return Err(internal("STRIGOI_INVALID_SUCCESSION_LINEAGE"));
        }
        link = prior;
    }
}
