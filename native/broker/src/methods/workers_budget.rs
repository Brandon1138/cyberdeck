use super::*;
use crate::{
    methods::sessions::core::SessionCore,
    runtime::contract::{SessionLookupPort, WorkerBudgetObservation},
};
use store::NativeTranscriptReader;

fn canonical(mut value: Value) -> Result<String, RpcError> {
    value.sort_all_objects();
    hash_json(&value)
}
fn amount(v: &Value) -> f64 {
    v["amount"].as_f64().unwrap_or_default()
}
pub(super) fn stable_uuid(seed: &str) -> String {
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&Sha256::digest(seed.as_bytes())[..16]);
    bytes[6] = bytes[6] & 15 | 64;
    bytes[8] = bytes[8] & 15 | 128;
    Uuid::from_bytes(bytes).to_string()
}

impl Context<'_> {
    pub(super) fn register_budget(&mut self, input: &Value, decl: &Value) -> MethodResult {
        let id = text(&input["subjectId"]);
        let m = Mutation {
            id: text(&input["mutationId"]),
            op: "register",
            actor: &input["actor"],
            reason: text(&input["reason"]),
        };
        let hash = canonical(json!({"budget":decl,"subjectId":id}))?;
        if let Some(receipt) = self.receipt(m.id, m.op)? {
            if receipt["requestHash"] != hash {
                return Err(collision(m.id, "a different register request"));
            }
            return self.replay_ownership(&receipt);
        }
        let now = self.now();
        let token = self.hooks.token();
        let mut s = self.new_subject(input, &now, Some(&token));
        if self.state().subjects.contains_key(id) {
            return Err(collision(m.id, "an existing worker registration"));
        }
        s["budget"] = json!({"schemaVersion":1,"declaration":decl,"revision":1,
            "measurement":{"status":"unknown","reason":"No compatible broker measurement has been observed"},
            "providerRemaining":{"status":"unavailable","reason":"Provider-wide remaining usage is unavailable"},
            "enforcement":{"state":"active"},"createdAt":now,"updatedAt":now});
        let broker = actor("cyberdeck-broker");
        let declare = Mutation {
            op: "budget-declare",
            actor: &broker,
            ..m
        };
        let changes = json!({"subjects":[s],"audits":[self.audit(&m,None,&s,"ACQUIRED"),self.audit(&declare,Some(&s),&s,"DECLARED_DURING_REGISTRATION")],
            "liveness":[self.connected(m.actor,&now,"subject registration")]});
        let r = result(
            m.id,
            m.op,
            vec![outcome(&s, "ACQUIRED", Some(&token), None)],
        )?;
        self.persist(m.id, m.op, &r, changes, Some(&hash))?;
        Ok(r)
    }

    fn save_budget(
        &mut self,
        mut s: Value,
        op: &str,
        request: Value,
        outcome: &str,
    ) -> MethodResult {
        let mid = text(&request["mutationId"]);
        if self.receipt(mid, op)?.is_some() {
            return Ok(Value::Null);
        }
        let mut hashed = request.clone();
        if !mid.starts_with("worker-budget:deadline:") {
            remove(&mut hashed, "mutationId")
        }
        let hash = canonical(hashed)?;
        let m = Mutation {
            id: mid,
            op,
            actor: &actor("cyberdeck-broker"),
            reason: text(&request["reason"]),
        };
        let changed = outcome != "STALE_IGNORED";
        if changed {
            s["updatedAt"] = s["budget"]["updatedAt"].clone();
        }
        let b = &s["budget"];
        let r = json!({"mutationId":mid,"operation":op,"subjectId":s["subjectId"],"revision":b["revision"],"changed":changed,"idempotentReplay":false,"budget":b});
        let audit = self.audit(&m, Some(&s), &s, outcome);
        let changes = if changed {
            json!({"subjects":[s],"audits":[audit]})
        } else {
            json!({"audits":[audit]})
        };
        self.persist(mid, op, &r, changes, Some(&hash))?;
        if !changed {
            return Ok(Value::Null);
        }
        if let Some(w) = self.local.watch.upgrade() {
            w.track(&s)
        }
        Ok(b.clone())
    }

    pub(super) fn observe_budget(
        &mut self,
        id: &str,
        runtime: WorkerBudgetObservation,
        telemetry: &Value,
    ) -> MethodResult {
        let Some(mut s) = self.state().subjects.get(id).cloned() else {
            return Ok(Value::Null);
        };
        let now = self.now();
        let started = millis(text(&s["origin"]["createdAt"]));
        let b = &mut s["budget"];
        let rev = num(&b["revision"]);
        let old = text(&b["enforcement"]["state"]).to_owned();
        if rev == 0 || old.starts_with("hard-") {
            return Ok(Value::Null);
        }
        let wall = b["declaration"]["allocation"]["unit"] == "wall-clock-ms";
        let previous = b["measurement"].clone();
        let remaining = b["providerRemaining"].clone();
        let mut request = Value::Null;
        if wall {
            b["measurement"] = json!({"status":"known","unit":"wall-clock-ms","amount":amount(&previous).max((millis(&now)-started) as f64),"source":"wall-clock","quality":"approximate","observedAt":now,"staleAfterMs":10000});
        } else {
            let (reading, observed) = measure(b, runtime, telemetry, &now);
            if reading.is_null() && observed.is_null() {
                return Ok(Value::Null);
            }
            // Fingerprint the submitted observation, even if the monotonic
            // fold discards it. A stale reading still has a durable receipt.
            let measurement = if reading.is_null() {
                &previous
            } else {
                &reading
            };
            request = json!({"measurement":measurement,"providerRemaining":observed});
            let digest = hash_json(&request)?;
            request["mutationId"] = format!("worker-budget:observe:{id}:{}", &digest[..32]).into();
            request["subjectId"] = id.into();
            request["reason"] = "broker usage observation".into();
            if previous == b["measurement"] && remaining == b["providerRemaining"] {
                return self.save_budget(s, "budget-observe", request, "STALE_IGNORED");
            }
        }
        let ratio = amount(&b["measurement"]) / amount(&b["declaration"]["allocation"]);
        let state = if ratio >= 1.0 {
            "hard-reached"
        } else if old == "active"
            && ratio
                >= b["declaration"]["policy"]["softLimitRatio"]
                    .as_f64()
                    .unwrap_or(0.8)
        {
            "soft-pending"
        } else {
            &old
        };
        if state != old {
            b["enforcement"] = json!({"state":state,"revision":rev,"reachedAt":now})
        } else if wall {
            return Ok(Value::Null);
        }
        b["updatedAt"] = now.into();
        if wall {
            let request = json!({"mutationId":format!("worker-budget:deadline:{id}:r{rev}:{state}"),"reason":"worker wall-clock deadline"});
            self.save_budget(s, "budget-enforce", request, &state.to_uppercase())
        } else {
            self.save_budget(s, "budget-observe", request, "OBSERVED")
        }
    }

    pub(super) fn advance(&mut self, id: &str, rev: u64, soft: bool) -> MethodResult {
        let mut s = self
            .state()
            .subjects
            .get(id)
            .cloned()
            .ok_or_else(|| internal("SUBJECT_NOT_FOUND"))?;
        let b = &mut s["budget"];
        let (from, to, stamp, reason) = if soft {
            (
                "soft-pending",
                "soft-notified",
                "notifiedAt",
                "broker persisted wrap-up instruction",
            )
        } else {
            (
                "hard-reached",
                "hard-stop-requested",
                "stopRequestedAt",
                "broker stopped worker at hard budget cap",
            )
        };
        if b["revision"] != rev || b["enforcement"]["state"] != from {
            return Ok(Value::Null);
        }
        let now = self.now();
        b["enforcement"]["state"] = to.into();
        b["enforcement"][stamp] = now.clone().into();
        b["updatedAt"] = now.into();
        let request = json!({"mutationId":format!("worker-budget:{to}:{id}:r{rev}"),"subjectId":id,"expectedRevision":rev,"state":to,"reason":reason});
        self.save_budget(s, "budget-enforce", request, &to.to_uppercase())
    }
}

fn measure(b: &mut Value, r: WorkerBudgetObservation, t: &Value, now: &str) -> (Value, Value) {
    let usage = &t["providerUsage"];
    let left = &b["providerRemaining"];
    let prior = &b["measurement"];
    let used = amount(prior);
    let mut next = Value::Null;
    let mut remaining = Value::Null;
    if let Some(percent) = usage["remainingPercent"].as_f64() {
        remaining = json!({"status":"available","unit":"percent","amount":percent,"quality":"approximate","observedAt":usage["observedAt"],"staleAfterMs":60000});
        if b["declaration"]["allocation"]["unit"] == "percent" {
            let delta = if left["status"] == "available" && left["unit"] == "percent" {
                (amount(left) - percent).max(0.0)
            } else {
                0.0
            };
            next = json!({"status":"known","unit":"percent","amount":used+delta,"source":"provider-telemetry","quality":"approximate","observedAt":usage["observedAt"],"staleAfterMs":60000,"generation":r.generation});
        }
    }
    if b["declaration"]["allocation"]["unit"] == "tokens"
        && let Some(tokens) = t["totalTokens"].as_u64().or(r.token_count)
    {
        let baseline = if prior["generation"] == r.generation {
            prior["generationBaseline"].as_f64().unwrap_or_default()
        } else {
            used
        };
        let exact = t["totalTokens"].is_number();
        next = json!({"status":"known","unit":"tokens","amount":used.max(baseline+tokens as f64),"source":if exact{"provider-telemetry"}else{"terminal-token-counter"},"quality":if exact{"exact"}else{"approximate"},"observedAt":t["tokenObservedAt"].as_str().unwrap_or(now),"staleAfterMs":if exact{60000}else{10000},"generation":r.generation,"generationBaseline":baseline});
    }
    let current = |incoming: &Value, old: &Value| {
        incoming.is_object()
            && (old.get("observedAt").is_none()
                || millis(text(&incoming["observedAt"])) >= millis(text(&old["observedAt"])))
    };
    if current(&next, prior) {
        b["measurement"] = next.clone()
    }
    if current(&remaining, &b["providerRemaining"]) {
        b["providerRemaining"] = remaining.clone()
    }
    (next, remaining)
}

pub(super) fn telemetry(
    shared: &Shared,
    r: &Value,
    reader: &mut Option<NativeTranscriptReader>,
    weekly: bool,
) -> Value {
    let mut read = || -> store::Result<Value> {
        if reader.is_none() {
            let home = std::env::home_dir().unwrap_or_default();
            let root = if r["provider"] == "claude" {
                home.join(".claude/projects")
            } else {
                std::env::var_os("CODEX_HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| home.join(".codex"))
                    .join("sessions")
            };
            let sources = store::NativeSources::new(&shared.ctx.state_dir, &root, &root)?;
            let mut input = r.clone();
            input["sessionId"] = r["id"].clone();
            let source = shared.transcript.lock().resolve_native(&sources, &input)?;
            *reader = Some(NativeTranscriptReader::new(source));
        }
        let reader = reader.as_mut().expect("initialized");
        reader.refresh_observations(&live::now())?;
        Ok(reader.read_provider_budget_telemetry(weekly))
    };
    read().unwrap_or_else(|_| {
        *reader = None;
        Value::Null
    })
}

pub(super) fn check(
    shared: &Arc<Shared>,
    core: &SessionCore,
    id: &str,
    reader: &mut Option<NativeTranscriptReader>,
) -> MethodResult {
    let Ok(r) = core.get(id) else {
        return Ok(Value::Null);
    };
    if !r["exitCode"].is_null() || r["executionState"] != "active" {
        return Ok(Value::Null);
    }
    let service = Service::new(shared.clone());
    let Some(feed) = observers::feed(shared) else {
        return Ok(Value::Null);
    };
    let current = service.run(vec![], |cx| {
        Ok(cx
            .state()
            .subjects
            .get(id)
            .map(|s| s["budget"].clone())
            .unwrap_or_default())
    })?;
    if current.is_null() {
        return Ok(Value::Null);
    }
    let wall = current["declaration"]["allocation"]["unit"] == "wall-clock-ms";
    let pending = matches!(
        text(&current["enforcement"]["state"]),
        "soft-pending" | "hard-reached"
    );
    let t = if wall || pending {
        Value::Null
    } else {
        telemetry(
            shared,
            &r,
            reader,
            current["declaration"]["resource"] == "weekly",
        )
    };
    let runtime = core
        .registry()
        .worker_budget_observation(id)
        .map_err(live::rpc)?;
    if r["generation"].as_u64().unwrap_or(1) != runtime.generation {
        *reader = None;
        return Ok(Value::Null);
    }
    let next = service.run(vec![], |cx| cx.observe_budget(id, runtime, &t))?;
    let b = if next.is_null() {
        current
    } else {
        feed.append_budget_notification(id, &next)?;
        next
    };
    let rev = num(&b["revision"]);
    let soft = match text(&b["enforcement"]["state"]) {
        "soft-pending" => true,
        "hard-reached" => false,
        _ => return Ok(Value::Null),
    };
    if core.worker_truth(id).is_ok_and(|t| t["terminal"] == true) {
        return Ok(Value::Null);
    }
    if soft {
        let message = "Scoped worker budget reached its soft limit. Wrap up current work now, preserve results, and summarize remaining work before the hard cap stops further work.";
        feed.enqueue_broker(&json!({"actorSessionId":r["parentSessionId"].as_str().unwrap_or(id),"targetSessionId":id,"message":message,"messageId":stable_uuid(&format!("worker-budget:soft:{id}:{rev}"))}))?;
    } else {
        live::block(core.stop(id, false)).map_err(live::rpc)?;
    }
    let final_budget = service.run(vec![], |cx| cx.advance(id, rev, soft))?;
    if !final_budget.is_null() {
        feed.append_budget_notification(id, &final_budget)?;
    }
    Ok(Value::Null)
}
