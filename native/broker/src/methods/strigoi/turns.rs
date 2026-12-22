use super::{
    lifecycle::{Next, Step, at},
    *,
};
use crate::store::strigoi::Turn;
impl Control {
    pub(super) fn wait_boundary(&self, s: &Value, epoch: u64, b: Boundary) -> Step {
        let start = at(&s["transition"]["requestedAt"]);
        if b == Boundary::Modal || start != 0 && self.now() >= start + 120000 {
            self.hold(
                s,
                epoch,
                if b == Boundary::Modal {
                    "provider-permission-modal"
                } else {
                    "awaiting-safe-boundary"
                },
                "The incumbent is not at a confirmed safe boundary; ongoing work is not killed.",
            )
        } else if start == 0 {
            Ok(Next::Wait)
        } else {
            Ok(Next::By(start + 120000))
        }
    }
    pub(super) fn turn_event(
        &self,
        who: &Value,
        id: &str,
        controller: Option<&str>,
        intent: Option<(&str, &str)>,
    ) -> Result<()> {
        // Preserve cursor, archive and transcript order with the other binding writers.
        self.store.with_authority(|| {
            let cursor = self
                .shared
                .transcript
                .lock()
                .reserve_cursor()
                .map_err(store_error)?;
            let mut event = json!({"id":self.env.uuid(),"cursor":cursor,"sessionId":who["sessionId"],"occurredAt":self.env.now(),"kind":"instruction","source":"broker"});
            if let Some((kind, prompt)) = intent {
                event["text"] = prompt.into();
                event["data"] = json!({"instructionId":id,"instructionState":"queued","successionKind":kind,"generation":who["generation"]});
            } else {
                event["data"] = json!({"instructionId":id,"generation":who["generation"],"successionOutcome":"terminated","instructionState":"undelivered"});
            }
            self.store
                .record_event(&event, controller)
                .map_err(store_error)?;
            self.shared
                .transcript
                .lock()
                .append_lifecycle(&event)
                .map_err(store_error)
        })
    }
    pub(super) fn turn(&self, s: &Value, epoch: u64, adoption: bool) -> Step {
        let reg = self.registry()?;
        let t = &s["transition"];
        let (kind, field, who) = if adoption {
            ("adoption", "adoptionTurn", &t["successor"])
        } else {
            ("checkpoint", "checkpointTurn", &t["predecessor"])
        };
        let attempt = &t[field];
        let count = num(&attempt["attempt"]);
        if !attempt.is_null() {
            let id = text(&attempt["id"]);
            let result = self.store.observe_turn(id, who).map_err(store_error)?;
            let outcome = text(&result["outcome"]);
            if outcome == "unknown" {
                let timeout = if result["nativeTurnObserved"] == true {
                    600
                } else {
                    120
                };
                let deadline = at(&attempt["startedAt"]) + timeout * 1000;
                if self.now() < deadline {
                    return Ok(Next::By(deadline));
                }
                return self.hold(s, epoch, &format!("{kind}-outcome-unresolved"), &format!("{timeout}-second attempt elapsed; rendered/submitted execution is unresolved and will not be retyped."));
            }
            if outcome == "completed" {
                if adoption {
                    let a = &result["adoption"];
                    if a["identity"] != *who
                        || a["packetHash"] != t["packet"]["sha256"]
                        || a["coverageId"] != t["packet"]["coverageId"]
                    {
                        return self.hold(
                            s,
                            epoch,
                            "adoption-invalid",
                            "Completed provider turn is not a valid packet adoption receipt.",
                        );
                    }
                    if let Err(e) = self.acknowledge(who.clone(), a, &format!("adopt:{id}")) {
                        if e.message.contains("STRIGOI_UNKNOWN_") || e.code == "INVALID_REQUEST" {
                            return self.hold(s, epoch, "adoption-invalid", &format!("Adoption does not validate against captured coverage: Error: {}", e.message));
                        }
                        return Err(e);
                    }
                } else if blank(text(&result["checkpoint"])) {
                    return self.hold(
                        s,
                        epoch,
                        "checkpoint-invalid",
                        "Checkpoint turn completed without checkpoint prose.",
                    );
                }
                if attempt["outcome"] == "completed" {
                    return Ok(Next::Again);
                }
            } else if outcome != "terminated" {
                return Ok(Next::Wait);
            }
            if attempt["outcome"] != outcome {
                let fresh = self.read()?;
                if fresh["transition"]["id"] != t["id"] || fresh["transition"][field]["id"] != id {
                    return Ok(Next::Idle);
                }
                let mut ended = attempt.clone();
                ended["outcome"] = outcome.into();
                ended["endedAt"] = self.env.now().into();
                if let Some(usage) = result.get("usage") {
                    ended["usage"] = usage.clone()
                }
                let persisted = self.update(&fresh, epoch, |n| {
                    let t = &mut n["transition"];
                    t[field] = ended.clone();
                    ended["kind"] = kind.into();
                    if let Some(items) = t["turnHistory"].as_array_mut() {
                        items.retain(|a| a["id"] != id)
                    }
                    append(t, "turnHistory", ended);
                    if outcome == "completed" {
                        remove(n, "hold")
                    }
                })?;
                if outcome == "completed" {
                    return Ok(persisted);
                }
                return Ok(Next::Wait);
            }
            if count >= 2 {
                return self.hold(
                    s,
                    epoch,
                    &format!("{kind}-retries-exhausted"),
                    "Two terminated attempts exhausted; no unbounded inference retries.",
                );
            }
        }
        let boundary = reg.boundary(who)?;
        if boundary != Boundary::Safe {
            if count > 0 {
                let deadline = at(&attempt["startedAt"]) + 120000;
                if boundary != Boundary::Modal && self.now() < deadline {
                    return Ok(Next::By(deadline));
                }
                return self.hold(
                    s,
                    epoch,
                    if boundary == Boundary::Modal {
                        "provider-permission-modal"
                    } else {
                        "awaiting-safe-boundary"
                    },
                    "The refused turn awaits a confirmed safe boundary before retry.",
                );
            }
            if boundary == Boundary::Modal {
                return self.hold(s, epoch, "provider-permission-modal", "The provider startup prompt requires operator attention before recovery input.");
            }
            return if adoption {
                Ok(Next::Wait)
            } else {
                self.wait_boundary(s, epoch, boundary)
            };
        }
        let id = self.env.uuid();
        let started = self.env.now();
        let deadline = jsjson::date_parse_ms(&started).unwrap_or_default() + 120000;
        let next = json!({"id":id,"attempt":count+1,"startedAt":started,"outcome":"unknown"});
        if !matches!(
            self.update(s, epoch, |n| {
                self.phase(
                    n,
                    if adoption {
                        "adopting"
                    } else {
                        "checkpointing"
                    },
                );
                n["transition"][field] = next;
            })?,
            Next::Again
        ) {
            return Ok(Next::Wait);
        }
        let attempt = self.read()?;
        if attempt["transition"]["id"] != t["id"] || attempt["transition"][field]["id"] != id {
            return Ok(Next::Idle);
        }
        let current = attempt.clone();
        let pending = self
            .deadlines
            .start(move |control| control.submit_attempt(&current, epoch, adoption, deadline))?;
        if self.deadlines.wait(&pending)?.is_none() {
            return self.hold(
                &attempt,
                epoch,
                &format!("{kind}-outcome-unresolved"),
                "120-second submission elapsed with unknown execution; no concurrent retry.",
            );
        }
        Ok(Next::By(deadline))
    }
    fn submit_attempt(&self, s: &Value, epoch: u64, adoption: bool, deadline: i64) -> Result<()> {
        let t = &s["transition"];
        let (kind, field, who, turn) = if adoption {
            ("adoption", "adoptionTurn", &t["successor"], Turn::Adoption)
        } else {
            (
                "checkpoint",
                "checkpointTurn",
                &t["predecessor"],
                Turn::Checkpoint,
            )
        };
        let id = text(&t[field]["id"]);
        if !self.successor_available(who)? {
            return Err(internal("STRIGOI_STALE_INCARNATION"));
        }
        if self.store.has_turn_intent(id, who).map_err(store_error)? {
            return Ok(());
        }
        let controller = self.agents().resident_generation(s, None)?;
        let prompt = self
            .store
            .turn_prompt(turn, who, t.get("packet"), controller.as_deref())
            .map_err(store_error)?;
        self.turn_event(who, id, controller.as_deref(), Some((kind, &prompt)))?;
        let activate = |apply: &mut dyn FnMut() -> Result<()>| {
            self.store.with_authority(|| {
                let state = self.read()?;
                if !self.permits(epoch)
                    || state["desired"] != "enabled"
                    || state["transition"]["id"] != t["id"]
                    || state["transition"][field]["id"] != id
                    || identity(&state) != *who
                    || self.now() >= deadline
                    || !self.successor_available(who)?
                {
                    return Err(code("STRIGOI_SUBMISSION_FENCED"));
                }
                apply()
            })
        };
        if !self.registry()?.submit(who, id, prompt, &activate)? {
            self.turn_event(who, id, controller.as_deref(), None)?;
        }
        Ok(())
    }
}
