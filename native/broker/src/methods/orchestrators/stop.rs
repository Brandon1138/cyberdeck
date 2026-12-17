use crate::methods::agents::live::*;

impl Live {
    pub(crate) fn inspect(&self, p: &Value) -> MethodResult {
        let b = self.require(text(&p["actorSessionId"]), true)?;
        self.inspection(p, &b, false)
    }

    fn inspection(&self, p: &Value, b: &Value, stop: bool) -> MethodResult {
        let id = text(&p["targetSessionId"]);
        let refused = |outcome: &str, reason: &str| {
            Ok(json!({"outcome":outcome,"targetSessionId":id,"reason":reason}))
        };
        let Some(r) = self.get(id) else {
            return refused("DENIED", "Target session does not exist in this broker");
        };
        if r["kind"] != "orchestrator" {
            return refused("NOT_ORCHESTRATOR", "Target is not an orchestrator session");
        }
        if stop && p["actorSessionId"] == id {
            return refused(
                "DENIED",
                "An orchestrator cannot stop itself through the peer-control tool",
            );
        }
        let action = if stop { "stop" } else { "inspect" };
        if !allows(b, &format!("orchestrator.{action}"), &r["cwd"]) {
            return refused(
                "DENIED",
                &format!("Target is outside this orchestrator's {action} scope"),
            );
        }
        let mut target = json!({"sessionId":id,"generation":r["generation"].as_u64().unwrap_or(1),"provider":r["provider"],"executionState":r["executionState"]});
        if let Ok(truth) = self.core.worker_truth(id) {
            target["truth"] = truth;
        }
        copy(
            &mut target,
            &r,
            &["attentionState", "attachmentState", "cwd"],
        );
        target["processOwnedByBroker"] = self.core.registry().owns_process(id).map_err(rpc)?.into();
        target["lastObservedAt"] = r["updatedAt"].clone();
        if let Some(at) = r.get("meaningfulUpdatedAt") {
            target["lastMeaningfulActivityAt"] = at.clone()
        }
        if let Some(at) = self.core.registry().stop_requested_at(id).map_err(rpc)? {
            target["stopRequestedAt"] = at.into();
        }
        target["lastHeartbeatAt"] = Value::Null;
        copy(&mut target, &r, &["exitCode", "termination"]);
        let binding = self.binding(id)?;
        let mut info = json!({"bound":binding.is_some()});
        if let Some(b) = binding {
            copy(&mut info, &b, &["key", "createdBy"])
        }
        info["controlLease"] = Value::Null;
        let children: Vec<_> = array(&r["childIds"])
            .iter()
            .filter_map(|v| self.get(text(v)))
            .collect();
        let pending: Vec<_> = children
            .iter()
            .filter(|c| c["exitCode"].is_null())
            .map(|r| &r["id"])
            .collect();
        Ok(
            json!({"outcome":"INSPECTED","targetSessionId":id,"target":target,"binding":info,"impact":{"childCount":children.len(),"nonTerminalChildIds":pending}}),
        )
    }

    pub(crate) fn stop_orchestrator(&self, p: &Value, force: bool) -> MethodResult {
        let mode = if force { "force" } else { "graceful" };
        let id = text(&p["targetSessionId"]);
        let actor = text(&p["actorSessionId"]);
        let mut data = json!({"actorSessionId":actor,"targetSessionId":id,"observedGeneration":p["expectedGeneration"],"reason":p["reason"],"mode":mode,"authorityPath":"none"});
        let finish = |mut data: Value, mut out: Value, code: &str, reason: &str| {
            if !code.is_empty() {
                out["outcome"] = code.into();
            }
            if !reason.is_empty() {
                out["reason"] = reason.into();
            }
            out["mode"] = mode.into();
            data["outcome"] = out["outcome"].clone();
            data["detail"] = out["reason"].clone();
            self.audit("orchestrator.stop.result", id, data)?;
            Ok(out)
        };
        for recheck in [false, true] {
            let b = match self.require(actor, true) {
                Ok(b) => b,
                Err(e) => {
                    return finish(
                        data,
                        json!({"outcome":"DENIED","targetSessionId":id}),
                        "",
                        &e.message,
                    );
                }
            };
            data["authorityPath"] = "active-orchestrator-binding".into();
            let out = self.inspection(p, &b, true)?;
            if out["outcome"] != "INSPECTED" {
                return finish(data, out, "", "");
            }
            data["authorityPath"] = "scoped-capability-grant".into();
            let t = &out["target"];
            let generation = &t["generation"];
            if generation != &p["expectedGeneration"] {
                let reason = if recheck {
                    format!("Target changed to generation {generation} before stop execution")
                } else {
                    format!(
                        "Target generation is {generation}, not {}",
                        p["expectedGeneration"]
                    )
                };
                return finish(data, out, "TARGET_CHANGED", &reason);
            }
            if !array(&out["impact"]["nonTerminalChildIds"]).is_empty() {
                return finish(
                    data,
                    out,
                    "REQUIRES_HANDOFF",
                    if recheck {
                        "Target acquired non-terminal workers before stop execution"
                    } else {
                        "Target still owns non-terminal workers; MIK-55 handoff is required before stopping it"
                    },
                );
            }
            if !t["exitCode"].is_null() {
                if self.binding(id)?.is_some_and(|b| b["kind"] == "resident") {
                    block(self.core.stop(id, false)).map_err(rpc)?;
                }
                return finish(
                    data,
                    out,
                    "ALREADY_TERMINAL",
                    if recheck {
                        "Target became terminal before stop execution"
                    } else {
                        "Target provider process is already terminal"
                    },
                );
            }
            if matches!(text(&t["executionState"]), "active" | "starting") {
                return finish(
                    data,
                    out,
                    "APPROVAL_REQUIRED",
                    if recheck {
                        "Target became active before stop execution"
                    } else {
                        "Healthy live orchestrators require explicit operator authority"
                    },
                );
            }
            if t["processOwnedByBroker"] != true {
                return finish(
                    data,
                    out,
                    "DENIED",
                    if recheck {
                        "Target process ownership changed before stop execution"
                    } else {
                        "Target process is not owned by this broker instance"
                    },
                );
            }
            if force && !self.core.registry().is_stop_requested(id).map_err(rpc)? {
                return if recheck {
                    finish(
                        data,
                        out,
                        "TARGET_CHANGED",
                        "Graceful stop is no longer pending",
                    )
                } else {
                    finish(
                        data,
                        out,
                        "DENIED",
                        "Graceful stop must be requested before force escalation",
                    )
                };
            }
            if force
                && time::OffsetDateTime::parse(
                    text(&t["stopRequestedAt"]),
                    &time::format_description::well_known::Rfc3339,
                )
                .ok()
                .is_none_or(|at| time::OffsetDateTime::now_utc() - at < time::Duration::seconds(5))
            {
                return finish(
                    data,
                    out,
                    "DENIED",
                    "Graceful stop must remain pending for 5000ms before force escalation",
                );
            }
            if !recheck {
                self.audit("orchestrator.stop.requested", id, data.clone())?;
                continue;
            }
            block(self.core.stop(id, force)).map_err(rpc)?;
            let out = self.inspection(p, &b, true)?;
            let code = if out["target"]["exitCode"].is_null() {
                "STOP_REQUESTED"
            } else {
                "STOPPED"
            };
            return finish(data, out, code, "");
        }
        unreachable!()
    }
}
