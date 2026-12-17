//! Runtime operations inside the existing coordination service. Every entry
//! borrows its shared writer, publication barrier and in-memory token custodian.
use super::*;
use crate::{
    methods::agents::live::{self, Live},
    runtime::contract::SessionLifecyclePort,
};

#[path = "workers_budget.rs"]
mod budget;
#[path = "workers_checkpoint.rs"]
mod checkpoint;
#[path = "workers_recovery.rs"]
pub(crate) mod recovery;
#[path = "workers_watch.rs"]
pub(crate) mod watch;

pub(crate) fn launch(
    shared: Arc<Shared>,
    r: &Value,
    b: &Value,
    budget: Option<&Value>,
) -> MethodResult {
    launch_with(&Service::new(shared), r, b, budget)
}
fn launch_with(service: &Service, r: &Value, b: &Value, budget: Option<&Value>) -> MethodResult {
    let id = text(&r["id"]);
    let owner = controller(b);
    let mut input = registration::input_for(r, Some(&owner));
    let prefix = if budget.is_some() {
        "worker-budget"
    } else {
        "worker"
    };
    input["mutationId"] = format!("{prefix}:register:{id}").into();
    input["lifecycle"] = "working".into();
    input["actor"] = owner.clone();
    input["controller"] = owner.clone();
    input["reason"] = if budget.is_some() {
        format!("register broker-owned scoped budget for worker {id}")
    } else {
        "register worker at launch".into()
    }
    .into();
    service.run(vec![], |cx| {
        let result = match budget {
            None => cx.register(&input)?,
            Some(decl) => cx.register_budget(&input, decl)?,
        };
        cx.capture(&owner, &result);
        if budget.is_some()
            && let Some(w) = cx.local.watch.upgrade()
            && let Some(s) = cx.subject(id)
        {
            w.track(&s);
        }

        Ok(Value::Null)
    })
}

pub(crate) fn failed(shared: Arc<Shared>, id: &str, reason: &str) -> MethodResult {
    failed_with(&Service::new(shared), id, reason)
}
fn failed_with(service: &Service, id: &str, reason: &str) -> MethodResult {
    service.run(vec![], |cx| {
        if let Some(w) = cx.local.watch.upgrade() {
            w.unschedule(id);
        }
        let mut s = cx
            .subject(id)
            .ok_or_else(|| internal("SUBJECT_NOT_FOUND"))?;
        if s["lifecycle"] == "failed" {
            return Ok(Value::Null);
        }
        let m = Mutation {
            id: &format!("worker-budget:launch-failed:{id}"),
            op: "lifecycle",
            actor: &actor("cyberdeck-broker"),
            reason: &jsjson::utf16_slice(&format!("worker launch failed: {reason}"), 0, Some(1024)),
        };
        s["lifecycle"] = "failed".into();
        s["updatedAt"] = cx.now().into();
        let audit = cx.audit(&m, Some(&s), &s, "RECONCILED");
        cx.commit(json!({"subjects":[s],"audits":[audit]}))?;
        cx.changed(&json!({"outcomes":[{"subjectId":id}]}));
        Ok(Value::Null)
    })
}

pub(crate) fn submit(shared: Arc<Shared>, v: Value) -> MethodResult {
    let request = event::parse(&v)?;
    Service::new(shared).request(SUBMIT, Document(request))
}

fn answer(p: &Value, code: &str, detail: &str) -> Value {
    let mut out = json!({"action":p["action"],"workerId":p["workerId"],"code":code});
    if !detail.is_empty() {
        out["detail"] = detail.into();
    }
    out
}
pub(crate) fn delivery(record: &Value) -> &'static str {
    match text(&record["status"]) {
        "rendered" => "rendered",
        "undelivered" => "undelivered",
        _ => "queued",
    }
}
impl Context<'_> {
    fn authorize_worker(&mut self, p: &Value) -> MethodResult {
        let id = text(&p["workerId"]);
        let action = text(&p["action"]);
        let b = self.require_binding(text(&p["actorSessionId"]))?;
        if self
            .session(id)
            .is_some_and(|r| r["kind"] == "orchestrator")
            && self.binding(id)?.is_some_and(|b| b["kind"] == "resident")
        {
            return Err(RpcError::new(
                "STRIGOI_LIFECYCLE_REQUIRED",
                "Strigoi requires resident lifecycle control; use strigoi suspend or the authorized orchestrator stop path",
            ));
        }
        self.reconcile(id, false)?;
        let Some(s) = self.subject(id) else {
            return Ok(answer(
                p,
                "SUBJECT_NOT_FOUND",
                "No lease subject is registered for this worker; acquire a lease first",
            ));
        };
        let capability = if action == "stop" {
            "worker.start"
        } else {
            "thread.enqueue"
        };
        let cwd = self
            .session(id)
            .and_then(|r| r.get("cwd"))
            .unwrap_or(&s["resources"]["worktreePath"]);
        if !live::allows(&b, capability, cwd) {
            return Ok(answer(
                p,
                "DENIED",
                &format!("{capability} over this worker is outside this orchestrator's grant"),
            ));
        }
        let c = controller(&b);
        let cid = text(&c["controllerId"]);
        let Some(token) = self.credential(cid, id).map(|t| t.token.clone()) else {
            let held = s["lease"]["controller"]["controllerId"].as_str();
            let detail=held.map(|c|format!("Lease is held by {c}; acquire or adopt before controlling this worker")).unwrap_or_else(||"This broker holds no lease token for this controller; acquire or adopt the lease first".into());
            let mut out = answer(
                p,
                if held == Some(cid) {
                    "OWNERSHIP_LOST"
                } else {
                    "NOT_CONTROLLER"
                },
                &detail,
            );
            if let Some(held) = held {
                out["currentController"] = held.into();
            }
            out["leaseExpiresAt"] = s["lease"]["expiresAt"].clone();
            return Ok(out);
        };
        let m = Mutation {
            id: &format!("ctl:{action}:{}", self.id()),
            op: "renew",
            actor: &c,
            reason: &format!("{action}: {}", text(&p["reason"])),
        };
        let result = self.mutate_one(&m, id, Some(&token), None)?;
        let first = &result["outcomes"][0];
        if first["code"] != "ALREADY_CONTROLLED" {
            self.local.credentials.remove(&(cid.into(), id.into()));
            let mut out = answer(
                p,
                if first["code"] == "ORPHANED" {
                    "LEASE_EXPIRED"
                } else {
                    "OWNERSHIP_LOST"
                },
                first["message"]
                    .as_str()
                    .unwrap_or("Controller authority is no longer current"),
            );
            if let Some(held) = first["currentController"].get("controllerId") {
                out["currentController"] = held.clone();
            }
            extend(&mut out, first, &["leaseExpiresAt"]);
            return Ok(out);
        }
        if action != "stop" && terminal(&s) {
            let mut out = answer(p, "WORKER_TERMINAL", "");
            out["lifecycle"] = s["lifecycle"].clone();
            out["detail"] =
                "Worker reached a terminal lifecycle; it accepts no further instruction".into();
            return Ok(out);
        }
        if action == "stop" && self.session(id).is_none_or(|r| !r["exitCode"].is_null()) {
            let prior = &self.state().subjects[id];
            let mut next = prior.clone();
            next["lifecycle"] = "stopped".into();
            next["updatedAt"] = self.now().into();
            let m = Mutation {
                id: &format!("ctl:stop:lifecycle:{}", self.id()),
                op: "lifecycle",
                actor: &c,
                reason: m.reason,
            };
            let audit = self.audit(&m, Some(prior), &next, "ALREADY_CONTROLLED");
            let r = ownership::result(
                m.id,
                m.op,
                vec![outcome(&next, "ALREADY_CONTROLLED", None, None)],
            )?;
            let observation = self.connected(&c, &self.now(), "lifecycle call");
            self.persist(
                m.id,
                m.op,
                &r,
                json!({"subjects":[next],"audits":[audit],"liveness":[observation]}),
                None,
            )?;
            let mut out = answer(p, "ALREADY_TERMINAL", "");
            out["mode"] = p["mode"].clone();
            out["lifecycle"] = "stopped".into();
            if let Some(r) = self.session(id) {
                extend(&mut out, r, &["executionState", "exitCode"])
            } else {
                out["detail"]="No broker session remains for this worker; the lease subject is marked stopped".into();
            }
            return Ok(out);
        }
        // Never return the lease, hash or credential through the wire.
        Ok(json!({"lifecycle":s["lifecycle"],"controller":c,"version":s["lease"]["version"]}))
    }
}
impl Live {
    pub(crate) fn authorize_worker(&self, p: &Value) -> MethodResult {
        let records = self
            .get(text(&p["workerId"]))
            .map(Arc::new)
            .into_iter()
            .collect();
        Service::new(self.shared.clone()).run(records, |cx| cx.authorize_worker(p))
    }

    pub(crate) fn control(&self, p: &Value) -> MethodResult {
        let control = self.feed.custody.lock().control.clone();
        let _exclusive = control.blocking_write();
        let id = text(&p["workerId"]);
        let a = self.authorize_worker(p)?;
        if a.get("code").is_some() {
            return Ok(a);
        }
        match text(&p["action"]) {
            "stop" => self.stop_worker(p, &a),
            "request_checkpoint" => self.checkpoint(p, Some(&a)),
            "answer_modal" => self.answer_worker(p, &a),
            _ => {
                let mut input = json!({"actorSessionId":p["actorSessionId"],"targetSessionId":id,"message":p["instruction"]});
                extend(&mut input, p, &["messageId"]);
                match self.feed.enqueue_instruction(&input) {
                    Ok(row) => {
                        let status = delivery(&row);
                        let mut out = answer(
                            p,
                            match status {
                                "rendered" => "RENDERED",
                                "undelivered" => "WORKER_TERMINAL",
                                _ => "QUEUED",
                            },
                            "",
                        );
                        out["lifecycle"] = a["lifecycle"].clone();
                        out["instructionId"] = row["id"].clone();
                        out["delivery"] = status.into();
                        extend(&mut out, &row, &["holdReason"]);
                        Ok(out)
                    }
                    Err(e) => Ok(answer(
                        p,
                        if e.code == "SESSION_NOT_FOUND" {
                            "SUBJECT_NOT_FOUND"
                        } else {
                            "DENIED"
                        },
                        &e.message,
                    )),
                }
            }
        }
    }

    fn stop_worker(&self, p: &Value, a: &Value) -> MethodResult {
        let id = text(&p["workerId"]);
        let registry = self.core.registry();
        let r = self.get(id).unwrap_or_default();
        let refuse = |code: &str, detail: &str, escalate: &str| {
            let mut out = answer(p, code, "");
            out["mode"] = p["mode"].clone();
            out["executionState"] = r["executionState"].clone();
            out["detail"] = detail.into();
            if !escalate.is_empty() {
                out["escalation"] = escalate.into()
            }
            Ok(out)
        };
        if !registry.owns_process(id).unwrap_or(false) {
            return refuse(
                "DENIED",
                "This broker instance does not own the worker process, so it cannot stop it",
                "",
            );
        }
        let force = p["mode"] == "force";
        if force {
            if !registry.is_stop_requested(id).unwrap_or(false) {
                return refuse(
                    "APPROVAL_REQUIRED",
                    "Graceful stop must be requested and observed before force escalation",
                    "Call cyberdeck_worker_ctl stop with mode graceful first",
                );
            }
            if registry
                .stop_requested_at(id)
                .ok()
                .flatten()
                .is_none_or(|at| millis(&live::now()) - millis(&at) < 5000)
            {
                return refuse(
                    "APPROVAL_REQUIRED",
                    "Graceful stop must remain pending for 5000ms before force escalation",
                    "Retry force after the grace period",
                );
            }
        }
        live::block(self.core.stop(id, force)).map_err(live::rpc)?;
        let current = self.get(id).unwrap_or_default();
        let terminal = !current["exitCode"].is_null();
        let lifecycle = if terminal {
            Service::new(self.shared.clone()).run(vec![Arc::new(current.clone())], |cx| {
                cx.reconcile(id, false)?;
                Ok(cx
                    .subject(id)
                    .map(|s| s["lifecycle"].clone())
                    .unwrap_or("stopped".into()))
            })?
        } else {
            a["lifecycle"].clone()
        };
        let mut out = answer(
            p,
            if terminal {
                "STOPPED"
            } else {
                "STOP_REQUESTED"
            },
            "",
        );
        out["mode"] = p["mode"].clone();
        out["lifecycle"] = lifecycle;
        extend(&mut out, &current, &["executionState", "exitCode"]);
        if !terminal {
            out["escalation"] = if force {
                "SIGKILL delivered; the process exit is reported through the session record"
            } else {
                "If the worker does not exit, call cyberdeck_worker_ctl stop with mode force"
            }
            .into();
        }
        Ok(out)
    }

    pub(crate) fn modal_audit(&self, p: &Value, c: &Value, d: &Value) -> MethodResult {
        let id = text(&p["workerId"]);
        Service::new(self.shared.clone()).run(vec![],|cx|{
            let reason=format!("provider={} kind={} fingerprint={} answer={}: {}",text(&d["provider"]),text(&d["kind"]),text(&d["fingerprint"]),text(&p["answer"]),text(&p["reason"]));
            let audit=json!({"auditId":cx.id(),"mutationId":format!("modal-answer:{id}:{}",cx.id()),"operation":"answer-modal","subjectId":id,"actor":c,"occurredAt":cx.now(),"reason":reason,"outcome":"ANSWERED"});
            cx.commit(json!({"audits":[audit]}))?;
            Ok(Value::Null)
        })
    }
}

#[cfg(test)]
#[path = "workers_tests.rs"]
mod tests;

/// Lease renewal is already committed when this advisory hook runs. The
/// coordinator owns both the execution lock and the attempt deadline.
pub(super) struct ExecutionHooks(pub(super) std::sync::Weak<Shared>);
impl Hooks for ExecutionHooks {
    fn renew_execution(&self, input: &Value) -> &'static str {
        let Some(shared) = self.0.upgrade() else {
            return "not-running";
        };
        let Some(exec) =
            observers::feed(&shared).and_then(|f| f.custody.lock().executions.upgrade())
        else {
            return "not-running";
        };
        // The batch is already published. Check storedLeaseMatches against
        // the durable expiry, never the projected moving heartbeat horizon.
        let id = text(&input["sessionId"]);
        let current = shared
            .coordination
            .locked(&shared.ctx.state_dir, &shared, |journal| {
                let state = journal.state();
                let now = self.now();
                let controller = text(&input["controllerId"]);
                let observation = state.liveness.get(controller).unwrap_or(&Value::Null);
                Ok(state.subjects.get(id).is_some_and(|s| {
                    let lease = &s["lease"];
                    lease["state"] == "active"
                        && lease["version"] == input["leaseVersion"]
                        && lease["controller"]["controllerId"] == controller
                        && lease["expiresAt"] == input["leaseExpiresAt"]
                        && millis(text(&lease["expiresAt"])) > millis(&now)
                        && !expired(s, observation, &now)
                }))
            });
        match current {
            Ok(true) => (),
            Ok(false) => return "not-running",
            Err(_) => return "unavailable",
        }
        live::block(exec.renew_attempt(id, text(&input["leaseExpiresAt"]))).unwrap_or_else(|e| {
            tracing::warn!(code=%e.code,"Attempt renewal failed");
            "unavailable"
        })
    }
}
pub(crate) fn bind_execution(
    feed: &live::Feed,
    runtime: &crate::runtime::exec::BrokerExecutionRuntime,
) {
    feed.custody.lock().executions = Arc::downgrade(&runtime.executions);
}
