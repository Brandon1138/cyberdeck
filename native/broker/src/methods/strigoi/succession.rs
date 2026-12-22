use super::{
    launch::DELAYS,
    lifecycle::{Next, Step, at, resume_required},
    *,
};
use crate::store::jobs::iso;
use indexmap::IndexMap;
impl Control {
    pub(super) fn commit_phase(&self, s: Value, renewal: bool) -> MethodResult {
        self.save_phase(s, renewal, None)
    }
    fn save_phase(&self, mut s: Value, renewal: bool, prior: Option<&str>) -> MethodResult {
        let id = if renewal {
            let marker = format!(
                "succession:{}:{}",
                prior.unwrap_or_else(|| text(&s["transition"]["id"])),
                num(&s["revision"]) + 1
            );
            s["transition"]["lastMutationId"] = marker.clone().into();
            marker
        } else {
            self.env.uuid()
        };
        self.save(s, &id)
    }
    pub(super) fn phase(&self, n: &mut Value, phase: &str) {
        n["transition"]["phase"] = phase.into();
        n["transition"]["phaseTimes"][phase] = self.env.now().into();
        remove(n, "hold")
    }
    /// A concurrent desired-state change fences the effect. A revision-only conflict
    /// forces another read instead of writing stale grants, receipts or source pins.
    pub(super) fn update(&self, s: &Value, epoch: u64, apply: impl FnOnce(&mut Value)) -> Step {
        self.store.with_authority(|| {
            let mut n = self.read()?;
            if !self.permits(epoch) || n["desired"] != "enabled" {
                return Ok(Next::Idle);
            }
            if n["revision"] != s["revision"] {
                return Ok(Next::Wait);
            }
            let renewal =
                n["transition"].get("predecessor").is_some() && !terminal(&n["transition"]);
            apply(&mut n);
            self.save_phase(n, renewal, s["transition"]["id"].as_str())?;
            Ok(Next::Again)
        })
    }
    pub(super) fn hold(&self, s: &Value, epoch: u64, kind: &str, detail: &str) -> Step {
        let t = &s["transition"];
        if s["hold"]["code"] != kind || s["hold"]["detail"] != detail {
            let ids: Vec<_> = ["predecessor", "successor"]
                .iter()
                .filter_map(|k| t[*k].get("sessionId"))
                .collect();
            self.update(s, epoch, |n| {
                n["hold"] = json!({"code":kind,"detail":detail,"sourceIds":ids})
            })?;
        }
        Ok(Next::Wait)
    }
    pub(super) fn retired(&self, s: &Value, who: &Value) -> Result<bool> {
        if self.registry()?.retired(who)? {
            return Ok(true);
        }
        let id = text(&who["sessionId"]);
        if !self.runtime.owns(id)
            && let Some(r) = self.record(id)?
            && r["generation"] == who["generation"]
        {
            return legacy::matches(s, &r);
        }
        Ok(false)
    }
    pub(super) fn successor_available(&self, who: &Value) -> Result<bool> {
        let id = text(&who["sessionId"]);
        Ok(self.runtime.owns(id)
            && self.record(id)?.is_some_and(|r| {
                r["generation"] == who["generation"]
                    && r.get("exitCode").is_some_and(Value::is_null)
            }))
    }
    pub(super) fn succession(&self, s: &Value, epoch: u64) -> Step {
        let t = &s["transition"];
        let old = &t["predecessor"];
        let next = &t["successor"];
        let phase = text(&t["phase"]);
        if !matches!(phase, "requested" | "checkpointing") {
            self.admission.freeze(old)
        }
        if !next.is_null() {
            self.admission.freeze(next)
        }
        if resume_required(s) || !self.permits(epoch) {
            return Ok(Next::Idle);
        }
        if matches!(phase, "committed" | "adopting" | "reconciling")
            && !self.successor_available(next)?
        {
            return self.replace(s, epoch);
        }
        let reg = self.registry()?;
        match phase {
            "requested" | "checkpointing" => {
                let mut checkpoint = None;
                if !self.retired(s, old)? && self.runtime.owns(text(&old["sessionId"])) {
                    if t.get("checkpointTurn").is_some() {
                        match self.turn(s, epoch, false)? {
                            Next::Again => {
                                checkpoint = self
                                    .store
                                    .observe_turn(text(&t["checkpointTurn"]["id"]), old)
                                    .map_err(store_error)?
                                    .get("checkpoint")
                                    .cloned()
                            }
                            other => return Ok(other),
                        }
                    }
                    let boundary = reg.boundary(old)?;
                    if boundary != Boundary::Safe {
                        return self.wait_boundary(s, epoch, boundary);
                    }
                    if s.get("latestPacket").is_none() && t.get("checkpointTurn").is_none() {
                        return self.turn(s, epoch, false);
                    }
                }
                if !self.admission.drain(old) {
                    return self.hold(s, epoch, "awaiting-safe-boundary", "120-second admission drain elapsed; the barrier remains closed and admitted work is not killed.");
                }
                let fresh = self.read()?;
                if !self.permits(epoch)
                    || fresh["desired"] != "enabled"
                    || fresh["transition"]["id"] != t["id"]
                    || !matches!(
                        text(&fresh["transition"]["phase"]),
                        "requested" | "checkpointing"
                    )
                {
                    return Ok(Next::Idle);
                }
                let (packet, size) = match self.seal(&fresh, checkpoint.as_ref()) {
                    Ok(prepared) => prepared,
                    Err(e)
                        if matches!(
                            e.code.as_str(),
                            "STRIGOI_IO_ERROR" | "EIO" | "ENOSPC" | "EROFS"
                        ) =>
                    {
                        return Err(e);
                    }
                    Err(e) => {
                        return self.hold(
                            &fresh,
                            epoch,
                            "continuity-evidence-unavailable",
                            &format!(
                                "Cannot seal original continuity evidence: Error: {}",
                                e.message
                            ),
                        );
                    }
                };
                self.update(&fresh, epoch, |n| {
                    n["transition"]["packet"] = packet;
                    n["transition"]["packetBytes"] = size.into();
                    self.phase(n, "sealed");
                })
            }
            "sealed" => self.update(s, epoch, |n| self.phase(n, "retiring")),
            "retiring" => {
                if !self.retired(s, old)? {
                    if t.get("stopRequestedAt").is_none()
                        && self.runtime.owns(text(&old["sessionId"]))
                    {
                        if !matches!(
                            self.update(s, epoch, |n| n["transition"]["stopRequestedAt"] =
                                self.env.now().into())?,
                            Next::Again
                        ) {
                            return Ok(Next::Wait);
                        }
                        if self.permits(epoch) {
                            reg.stop(old)?;
                        }
                        return Ok(Next::Again);
                    }
                    return self.hold(
                        s,
                        epoch,
                        "retirement-unconfirmed",
                        "No exact-generation observed retirement; no successor may launch.",
                    );
                }
                self.update(s, epoch, |n| {
                    n["transition"]["retirementConfirmedAt"] = self.env.now().into();
                    self.phase(n, "launching");
                })
            }
            "launching" => {
                if t["retirementConfirmedAt"].is_null() {
                    return self.hold(
                        s,
                        epoch,
                        "retirement-unconfirmed",
                        "No exact-generation observed retirement; no successor may launch.",
                    );
                }
                let deadline = at(&t["nextAttemptAt"]);
                if deadline > self.now() {
                    return Ok(Next::By(deadline));
                }
                if next.is_null() {
                    let attempts = num(&t["attempts"]);
                    if attempts >= 3 {
                        return self.hold(
                            s,
                            epoch,
                            "launch-retries-exhausted",
                            "Three passive launch attempts exhausted.",
                        );
                    }
                    return self.update(s, epoch, |n| {
                        let id = self.env.uuid();
                        let t = &mut n["transition"];
                        t["successor"] = json!({"sessionId":id,"incarnation":num(&t["expectedIncarnation"])+1,"generation":1});
                        t["attempts"] = (attempts + 1).into();
                        remove(t, "launchStartedAt");
                        remove(t, "nextAttemptAt");
                        append(n, "retainedSessionIds", id.into());
                        remove(n, "hold");
                    });
                }
                if t.get("launchStartedAt").is_none() {
                    if !matches!(
                        self.update(s, epoch, |n| {
                            n["transition"]["launchStartedAt"] = self.env.now().into();
                            remove(n, "hold")
                        })?,
                        Next::Again
                    ) {
                        return Ok(Next::Wait);
                    }
                    return self.launch(s, epoch, true);
                }
                self.resolve_launch(s, epoch, true)
            }
            "committed" => {
                let r = self
                    .record(text(&next["sessionId"]))?
                    .ok_or_else(|| code("SESSION_NOT_FOUND"))?;
                reg.observe(&s["activeBinding"], &r)?;
                self.update(s, epoch, |n| self.phase(n, "adopting"))
            }
            "adopting" => {
                if t["reason"] == "runtime-recovery" && t.get("adoptionTurn").is_none() {
                    if let Some(step) = self.complete_foreground(s, epoch)? {
                        return Ok(step);
                    }
                    let demand = self.needs_adoption(s)?;
                    if (t["adoptionDeferred"] == true) == demand {
                        // The demand change consumes this revision. The turn
                        // must reserve against the newly committed state.
                        return self.update(s, epoch, |n| {
                            n["transition"]["adoptionDeferred"] = json!(!demand);
                            remove(n, "hold")
                        });
                    }
                    if !demand {
                        return Ok(Next::Wait);
                    }
                }
                match self.turn(s, epoch, true)? {
                    Next::Again => {
                        let fresh = self.read()?;
                        let current = &fresh["transition"];
                        if current["id"] != t["id"]
                            || current["phase"] != "adopting"
                            || current["adoptionTurn"]["id"] != t["adoptionTurn"]["id"]
                            || current["adoptionTurn"]["outcome"] != "completed"
                            || current["packet"] != t["packet"]
                            || identity(&fresh) != *next
                        {
                            return Ok(Next::Wait);
                        }
                        self.update(&fresh, epoch, |n| self.phase(n, "reconciling"))
                    }
                    other => Ok(other),
                }
            }
            "reconciling" => self.reconcile(s, epoch),
            _ => Ok(Next::Idle),
        }
    }
    fn seal(&self, s: &Value, checkpoint: Option<&Value>) -> Result<(Value, usize)> {
        let controller = self.agents().resident_generation(s, None)?;
        let mut sources = self
            .store
            .capture_sources(controller.as_deref())
            .map_err(store_error)?;
        let mut prose = checkpoint.and_then(Value::as_str).unwrap_or("No model checkpoint is available. Reconstruct understanding from the original evidence; unrecorded thoughts are unknown.").to_owned();
        if let Some(packet) = s.get("latestPacket") {
            self.store
                .visit_packet(packet, |manifest, rows| {
                    prose = text(&manifest["prose"]).to_owned();
                    for mut row in array(&rows).iter().cloned() {
                        remove(&mut row, "text");
                        sources.push(row)
                    }
                    Ok(())
                })
                .map_err(store_error)?;
        }
        let refs: IndexMap<_, _> = sources
            .into_iter()
            .map(|r| (text(&r["coverageSourceId"]).to_owned(), r))
            .collect();
        let packet = self
            .store
            .write_packet(
                &s["transition"]["predecessor"],
                &prose,
                &refs.into_values().collect::<Vec<_>>(),
            )
            .map_err(store_error)?;
        let mut size = 0;
        self.store
            .visit_packet(&packet, |manifest, _| {
                if size == 0 {
                    size = jsjson::stringify(manifest)?.len()
                }
                Ok(())
            })
            .map_err(store_error)?;
        Ok((packet, size))
    }
    fn replace(&self, s: &Value, epoch: u64) -> Step {
        let t = &s["transition"];
        let next = &t["successor"];
        if at(&t["nextAttemptAt"]) > self.now() {
            return Ok(Next::Wait);
        }
        if !self.retired(s, next)? {
            return self.hold(
                s,
                epoch,
                "successor-unavailable",
                "Lost ownership is not an observed exit. Verify the exact host process and process group are absent (legacy identities need operator reconciliation); recovery will recheck without launching or sending adoption.",
            );
        }
        let n = num(&t["recoveryAttempts"]) as usize;
        if n >= 3 {
            return self.hold(s, epoch, "recovery-retries-exhausted", "Three replacements before usable recovery; inspect provider/auth evidence and explicitly resume to retry.");
        }
        if t.get("nextAttemptAt").is_none() {
            let due = self.now() + DELAYS[n];
            self.update(s, epoch, |s| {
                s["transition"]["nextAttemptAt"] = iso(due).into()
            })?;
            return Ok(Next::By(due));
        }
        self.update(s, epoch, |s| {
            let id = self.env.uuid();
            let mut prior = t.clone();
            prior["supersededBy"] = id.clone().into();
            append(s, "successionHistory", prior);
            s["transition"] = json!({"id":id,"expectedIncarnation":next["incarnation"],"predecessor":next,
                "reason":"runtime-recovery","recovery":true,"recoveryAttempts":n+1,"phase":"requested","attempts":0,
                "requestedAt":self.env.now(),"phaseTimes":{"requested":self.env.now()}});
            remove(s, "hold");
        })
    }
    pub(super) fn event(&self, s: &Value) {
        let t = &s["transition"];
        let who = t.get("successor").unwrap_or(&t["predecessor"]);
        let mut activity = self.shared.coordination.activity.lock();
        let Some(recorder) = activity.as_mut() else {
            return;
        };
        let mut turns = array(&t["turnHistory"]).to_vec();
        for (key, kind) in [
            ("checkpointTurn", "checkpoint"),
            ("adoptionTurn", "adoption"),
        ] {
            if let Some(turn) = t.get(key)
                && !turns.iter().any(|a| a["id"] == turn["id"])
            {
                let mut row = turn.clone();
                row["kind"] = kind.into();
                turns.push(row)
            }
        }
        for turn in &mut turns {
            if turn.get("usage").is_none() {
                turn["usage"] = Value::Null
            }
        }
        let mut event = json!({"schemaVersion":1,"eventId":self.env.uuid(),"runId":t["id"],"sessionId":who["sessionId"],"workerId":who["sessionId"],
            "generation":who["generation"],"sourceKey":format!("strigoi:{}:{}",text(&t["id"]),num(&s["revision"])),"kind":"worker.lifecycle","operation":"lifecycle","provenance":"broker","coverage":"partial",
            "outcome":if s.get("hold").is_some(){"unknown"}else{"observed"},"observedAt":s["updatedAt"],
            "payloadRef":format!("strigoi:revision:{}",num(&s["revision"])),"provider":s["selection"]["provider"],"model":s["selection"]["model"]});
        if let Some(start) = t.get("requestedAt") {
            event["startedAt"] = start.clone()
        }
        let mut data = json!({"transitionId":t["id"],"phase":t["phase"],"reason":t["reason"],"launchAttempts":t["attempts"],"checkpointAttempts":num(&t["checkpointTurn"]["attempt"]),"adoptionAttempts":num(&t["adoptionTurn"]["attempt"]),"phaseTimes":t.get("phaseTimes").cloned().unwrap_or_else(||json!({})),"usage":null,"turns":turns});
        for (k, v) in [
            ("packetManifestBytes", &t["packetBytes"]),
            ("checkpointOutcome", &t["checkpointTurn"]["outcome"]),
            ("adoptionOutcome", &t["adoptionTurn"]["outcome"]),
            ("hold", &s["hold"]["code"]),
        ] {
            if !v.is_null() {
                data[k] = v.clone()
            }
        }
        event["succession"] = data;
        if let Err(e) = recorder.capture_projection(event) {
            tracing::warn!(error=%e,"Strigoi activity capture failed")
        }
    }
}
