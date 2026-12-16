use super::*;

impl Feed {
    pub(super) fn predecessor(&self, r: &Value) -> Result<bool> {
        if r["bindingKey"] != "resident:strigoi" {
            return Ok(false);
        }
        let state = self
            .shared
            .bindings
            .lock()
            .resident_state()
            .map_err(store_error)?;
        if matches!(text(&state["transition"]["phase"]), "complete" | "aborted") {
            return Ok(false);
        }
        Self::lineage(&state, text(&r["actorSessionId"]), true)
    }

    fn lineage(state: &Value, actor: &str, protect: bool) -> Result<bool> {
        let mut t = &state["transition"];
        if t.is_null() {
            return Ok(false);
        }
        let mut found = false;
        let mut visited = HashSet::new();
        loop {
            found |= t["predecessor"]["sessionId"] == actor
                && (!protect
                    || matches!(
                        text(&t["phase"]),
                        "sealed"
                            | "retiring"
                            | "launching"
                            | "committed"
                            | "adopting"
                            | "reconciling"
                    ));
            let mut parents = rows(&state["successionHistory"])
                .iter()
                .filter(|p| p["supersededBy"] == t["id"]);
            let Some(prior) = parents.next() else {
                return Ok(found);
            };
            if parents.next().is_some()
                || !visited.insert(text(&t["id"]))
                || prior["predecessor"].is_null()
                || t["reason"] != "runtime-recovery"
                || t["recovery"] != true
                || prior["successor"].is_null()
                || !matches!(
                    text(&prior["phase"]),
                    "committed" | "adopting" | "reconciling"
                )
                || ["sessionId", "incarnation", "generation"]
                    .iter()
                    .any(|k| prior["successor"][k] != t["predecessor"][k])
            {
                return Err(internal("STRIGOI_INVALID_SUCCESSION_LINEAGE"));
            }
            t = prior;
        }
    }

    fn successor_binding(
        &self,
        previous: &str,
        successor: &Value,
        transition: &str,
        wait_actor: Option<&str>,
    ) -> MethodResult {
        let actor = text(&successor["sessionId"]);
        let state = self
            .shared
            .bindings
            .lock()
            .resident_state()
            .map_err(store_error)?;
        let link = &state["transition"];
        let binding = &state["activeBinding"];
        if state["desired"] != "enabled"
            || binding["sessionId"] != actor
            || state["incarnation"] != successor["incarnation"]
            || state["activeGeneration"] != successor["generation"]
            || self.sources().model.feed_session(actor)?["generation"] != successor["generation"]
            || link["id"] != transition
            || link["predecessor"]["sessionId"] != previous
            || !matches!(text(&link["phase"]), "reconciling" | "complete")
        {
            return Err(internal("STRIGOI_STALE_RECOVERY"));
        }
        if let Some(id) = wait_actor
            && !Self::lineage(&state, id, false)?
        {
            return Err(internal("STRIGOI_WAIT_CHANGED"));
        }
        self.shared
            .bindings
            .lock()
            .find_by_session_id(actor)
            .map_err(store_error)?
            .filter(|b| b["kind"] == "resident" && b["grant"] == binding["grant"])
            .ok_or_else(|| internal("STRIGOI_STALE_RECOVERY"))
    }

    fn successor_authorities(&self, current: &Value, binding: &Value) -> Result<Vec<Value>> {
        let sources = self.sources();
        let mut authorities = vec![];
        for a in rows(&current["authorities"]) {
            let id = text(&a["sessionId"]);
            let cwd = match sources.model.feed_session(id) {
                Ok(w) => &w["cwd"],
                Err(e) if e.code == "SESSION_NOT_FOUND" => &a["cwd"],
                Err(e) => return Err(e),
            };
            if !["thread.read", "thread.enqueue"]
                .iter()
                .all(|cap| Agents::feed_allows(binding, cap, Some(id), cwd))
            {
                return Err(RpcError::new(
                    "CAPABILITY_DENIED",
                    "Wait source grant changed",
                ));
            }
            let subject = sources
                .model
                .feed_subjects()?
                .get(id)
                .unwrap_or(&Value::Null);
            if subject["lease"]["controller"]["controllerId"] != current["controllerId"] {
                return Err(RpcError::new(
                    "OWNERSHIP_LOST",
                    "Wait source transferred away",
                ));
            }
            authorities
                .push(json!({"sessionId":id,"cwd":cwd,"leaseVersion":subject["lease"]["version"]}));
        }
        Ok(authorities)
    }

    // RT-SEAM(rt-jobs): the live succession driver calls this after worker
    // adoption and before transition completion, never on a packet alone.
    pub fn resume_for_successor(
        &self,
        previous: &str,
        successor: &Value,
        transition: &str,
    ) -> MethodResult {
        // Internal recovery admission validates the active generation and
        // historical pins without acquiring a frozen mutation permit.
        self.sources()
            .model
            .feed_binding(text(&successor["sessionId"]), false)?;
        self.serialized(|| {
            let check = |id: Option<&str>| self.successor_binding(previous, successor, transition, id);
            let cid = Agents::feed_controller(&check(None)?);
            let actor = text(&successor["sessionId"]);
            let record = self.update(&cid, |current| {
                let binding = check(None)?;
                let Some(r) = current else { return Ok(Value::Null) };
                if r["status"] == "cancelled" || r["actorSessionId"] == actor {
                    return Ok(r.clone());
                }
                if r["bindingKey"] != binding["key"] {
                    return Err(internal("STRIGOI_WAIT_CHANGED"));
                }
                let prior = text(&r["actorSessionId"]);
                check(Some(prior))?;
                if self.predecessor(r)? {
                    let preserved = self.refresh(r)?;
                    if preserved["status"] == "cancelled" {
                        return Ok(preserved);
                    }
                }
                let floor = num(&self.ledger(actor)?["completedTurns"]);
                let epoch = self.clock.id();
                let message = self.clock.id();
                let at = self.now();
                let mut next = r.clone();
                remove(&mut next, &["pendingIntent", "decision", "lastWake", "consumption", "reviewNotifiedAt"]);
                next["actorSessionId"] = json!(actor);
                next["epoch"] = json!(epoch);
                next["armedAt"] = json!(at);
                next["updatedAt"] = json!(at);
                next["recovery"] = json!("ready");
                next["readSequence"] = json!(0);
                next["receipts"] = json!([]);
                next["actorTurnFloor"] = json!(floor);
                next["succession"] = json!({"previousActor":prior,"previousEpoch":r["epoch"],"transitionId":transition});
                next["coverage"] = json!({"captured":r["coverage"]["captured"],"consumed":r["coverage"]["consumed"],"evaluated":[],"noticed":[],"submitted":[]});
                if let Some(intent) = r.get("pendingIntent") {
                    next["succession"]["pendingMessageId"] = intent["messageId"].clone();
                    if let Some(id) = intent.get("instructionId") {
                        next["succession"]["pendingInstructionId"] = id.clone()
                    }
                    next["pendingIntent"] = json!({"epoch":epoch,"messageId":message,"coverage":intent["coverage"],"createdAt":at,"readSequenceFloor":0});
                    next["lastWake"] = json!({"epoch":epoch,"messageId":message,"intendedAt":at});
                }
                let fresh = check(Some(prior))?;
                if !["thread.read", "thread.enqueue"].iter().all(|cap| Agents::feed_allows(&fresh, cap, Some(actor), &fresh["cwd"])) {
                    return Err(RpcError::new("CAPABILITY_DENIED", "Successor attention grant changed"));
                }
                let authorities = self.successor_authorities(r, &fresh)?;
                next["authorities"] = Value::Array(authorities.clone());
                let snap = self.capture(&next, &fresh, 1200)?;
                extend(&mut next, &snap, &["snapshotId", "gaps"]);
                next["coverage"]["captured"] = snap["captured"].clone();
                let final_binding = check(Some(prior))?;
                if final_binding["grant"] != fresh["grant"] || self.successor_authorities(r, &final_binding)? != authorities {
                    return Err(RpcError::new("OWNERSHIP_LOST", "Wait authority changed during capture"));
                }
                Ok(next)
            })?;
            if !record.is_null() {
                let updated = self.reconcile(&cid, record["epoch"].as_str())?;
                self.announce(&cid);
                return Ok(updated);
            }
            Ok(record)
        })
    }
}
