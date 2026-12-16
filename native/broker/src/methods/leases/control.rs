use super::*;

impl Context<'_> {
    pub(super) fn require_binding(&self, id: &str) -> MethodResult {
        self.binding(id)?.ok_or_else(|| {
            RpcError::new(
                "ACTOR_NOT_AUTHORIZED",
                format!(
                    "{id} holds no Cyberdeck orchestrator binding, so it has no controller identity"
                ),
            )
        })
    }
    pub(super) fn allows(&self, b: &Value, id: &str, s: &Value) -> bool {
        let grant = &b["grant"];
        if !array(&grant["capabilities"])
            .iter()
            .any(|c| c == "worker.start")
        {
            return false;
        }
        let cwd = self
            .session(id)
            .and_then(|r| r.get("cwd"))
            .or_else(|| s["resources"].get("worktreePath"));
        match text(&grant["scope"]["kind"]) {
            "fleet" => true,
            "self" => grant["subjectSessionId"] == id,
            "workspace" => cwd.is_some_and(|v| v == &grant["scope"]["cwd"]),
            _ => false,
        }
    }
}

pub(super) fn lease(cx: &mut Context<'_>, p: &Value) -> MethodResult {
    let b = cx.require_binding(text(&p["actorSessionId"]))?;
    let c = controller(&b);
    let id = p["mutationId"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("lease:{}", cx.id()));
    let m = Mutation {
        id: &id,
        op: text(&p["action"]),
        actor: &c,
        reason: text(&p["reason"]),
    };
    let mut response = json!({"action":m.op,"scope":p["scope"],"mutationId":m.id,"controllerId":c["controllerId"],"idempotentReplay":false});
    let results = if matches!(m.op, "acquire" | "adopt") {
        if p["scope"] == "worker" && p["preview"] != true {
            single(cx, &b, text(&p["workerId"]), &m, &mut response)?
        } else {
            batch(cx, &b, p, &m, &mut response)?
        }
    } else {
        authenticated(cx, &b, p, &m, &mut response)?
    };
    let mut summary = json!({});
    if p["preview"] == true {
        summary = json!({"eligible":array(&response["plan"]["eligible"]).len(),"blocked":array(&response["plan"]["blocked"]).len()});
    } else {
        for r in &results {
            let code = text(&r["code"]);
            summary[code] = json!(num(&summary[code]) + 1);
        }
    }
    let mut out = json!({});
    extend(
        &mut out,
        &response,
        &[
            "action",
            "scope",
            "mutationId",
            "controllerId",
            "idempotentReplay",
        ],
    );
    out["results"] = Value::Array(results);
    out["summary"] = summary;
    extend(&mut out, &response, &["plan", "aborted"]);
    Ok(out)
}

type Results = Result<Vec<Value>, RpcError>;
fn single(
    cx: &mut Context<'_>,
    binding: &Value,
    id: &str,
    m: &Mutation<'_>,
    response: &mut Value,
) -> Results {
    cx.reconcile(id, false)?;
    if !cx.state().subjects.contains_key(id) {
        cx.register_for_control(id, m.actor, m.reason)?;
    }
    let Some(s) = cx.state().subjects.get(id) else {
        return Ok(vec![
            json!({"workerId":id,"code":"NOT_ELIGIBLE","message":"No such worker session in this broker"}),
        ]);
    };
    if !cx.allows(binding, id, s) {
        return Ok(vec![
            json!({"workerId":id,"code":"NOT_ELIGIBLE","message":"Worker is outside this orchestrator's grant"}),
        ]);
    }
    let result = cx.mutate_one(m, id, None, None)?;
    cx.capture(m.actor, &result);
    response["idempotentReplay"] = result["idempotentReplay"].clone();
    Ok(array(&result["outcomes"]).iter().map(public).collect())
}

fn public(outcome: &Value) -> Value {
    let mut v = json!({"workerId":outcome["subjectId"],"code":outcome["code"]});
    extend(&mut v, outcome, &["leaseVersion", "leaseExpiresAt"]);
    if let Some(c) = outcome.get("currentController") {
        v["currentController"] = c["controllerId"].clone();
        v["currentControllerScope"] = c["scope"].clone();
    }
    extend(&mut v, outcome, &["message"]);
    v
}
fn lost(id: &str, s: Option<&Value>) -> Value {
    let mut v = json!({"workerId":id,"code":"OWNERSHIP_LOST"});
    if let Some(s) = s {
        v["leaseVersion"] = s["lease"]["version"].clone();
        v["leaseExpiresAt"] = s["lease"]["expiresAt"].clone();
        if let Some(c) = s["lease"].get("controller") {
            v["currentController"] = c["controllerId"].clone();
        }
        v["message"]="This broker holds no current lease token for this controller; acquire or adopt explicitly".into();
    } else {
        v["message"] = "No lease subject is registered for this worker".into();
    }
    v
}

fn selected(s: &Value, p: &Value) -> bool {
    match text(&p["scope"]) {
        "worker" => s["subjectId"] == p["workerId"],
        "wave" => s["origin"]["waveId"] == p["waveId"],
        _ => true,
    }
}

fn authenticated(
    cx: &mut Context<'_>,
    binding: &Value,
    p: &Value,
    m: &Mutation<'_>,
    response: &mut Value,
) -> Results {
    let cid = text(&m.actor["controllerId"]);
    let mut targets = vec![];
    let mut results = vec![];
    let now = cx.now();
    for (id, s) in &cx.state().subjects {
        if !selected(s, p)
            || s["lease"]["controller"]["controllerId"] != cid
            || !cx.allows(binding, id, s)
        {
            continue;
        }
        if let Some(credential) = cx.credential(cid, id) {
            targets.push((id.clone(), credential.token.clone()));
        } else {
            results.push(lost(id, Some(&cx.expired_copy(s, &now))));
        }
    }
    if targets.is_empty() {
        if p["scope"] == "worker" && results.is_empty() {
            let id = text(&p["workerId"]);
            results.push(lost(id, cx.subject(id).as_ref()));
        }
        return Ok(results);
    }
    let recipient = if m.op == "transfer" {
        let id = text(&p["newControllerSessionId"]);
        Some(cx.binding(id)?.as_ref().map(controller).ok_or_else(|| {
            RpcError::new("TRANSFER_TARGET_UNBOUND", format!(
                "Session {id} holds no stable orchestrator binding, so it cannot receive a lease"
            ))
        })?)
    } else {
        None
    };
    let mut replay = true;
    for (id, token) in targets {
        let sub = Mutation {
            id: &format!("{}:{id}", m.id),
            ..*m
        };
        let result = cx.mutate_one(&sub, &id, Some(&token), recipient.as_ref())?;
        replay &= result["idempotentReplay"] == true;
        results.extend(array(&result["outcomes"]).iter().map(public));
        if matches!(m.op, "release" | "transfer") {
            cx.local.credentials.remove(&(cid.into(), id));
        }
        if let Some(c) = &recipient {
            cx.capture(c, &result);
        }
    }
    response["idempotentReplay"] = replay.into();
    Ok(results)
}

fn plan(cx: &mut Context<'_>, binding: &Value, p: &Value, c: &Value) -> MethodResult {
    let mut eligible = vec![];
    let mut blocked = vec![];
    let now = cx.now();
    let preview = p["preview"] == true;
    for id in cx.state().subjects.keys().cloned().collect::<Vec<_>>() {
        let mut s = if preview {
            // listSubjects projects the whole preview at one instant.
            cx.expired_copy(&cx.state().subjects[&id], &now)
        } else {
            cx.reconcile(&id, false)?;
            let Some(s) = cx.subject(&id) else { continue };
            s
        };
        if s["subjectKind"] != "worker" || !selected(&s, p) || !cx.allows(binding, &id, &s) {
            continue;
        }
        let record = cx.session(&id);
        if preview && let Some(r) = record {
            s["lifecycle"] = registration::lifecycle(r).into();
        }
        let lease = &s["lease"];
        if terminal(&s) {
            blocked.push(json!({"workerId":id,"code":"WORKER_TERMINAL","detail":format!("Worker lifecycle is {}; nothing is left to control",text(&s["lifecycle"]))}));
            continue;
        }
        let Some(r) = record else {
            blocked.push(json!({"workerId":id,"code":"SUBJECT_UNKNOWN_TO_BROKER","detail":"Lease subject has no session in this broker; recovery would control nothing"}));
            continue;
        };
        if controlled(&s) && millis(&now) < millis(text(&lease["expiresAt"])) {
            let owner = &lease["controller"]["controllerId"];
            let (code, detail) = if owner == &c["controllerId"] {
                (
                    "ALREADY_CONTROLLED",
                    "This controller already holds the lease",
                )
            } else if lease["state"] == "contested" {
                (
                    "CONTESTED",
                    "Lease is contested by another controller; resolve the contest before adopting",
                )
            } else {
                ("LEASE_CONFLICT", "Another controller holds a live lease")
            };
            blocked.push(json!({"workerId":id,"code":code,"detail":detail,"currentController":owner,"leaseExpiresAt":lease["expiresAt"]}));
            continue;
        }
        let mut v = json!({"workerId":id,"taskId":s["origin"]["taskId"]});
        extend(&mut v, &s["origin"], &["waveId"]);
        v["lifecycle"] = s["lifecycle"].clone();
        v["leaseState"] = lease["state"].clone();
        if let Some(owner) = lease.get("controller") {
            v["priorController"] = owner["controllerId"].clone();
        }
        v["leaseExpiresAt"] = lease["expiresAt"].clone();
        v["via"] = if lease["state"] == "released" {
            "acquire"
        } else {
            "adopt"
        }
        .into();
        let (gate, unresolved) = event::summary(cx.state(), &id);
        v["decisionGate"] = gate.into();
        v["unresolvedEvents"] = unresolved.into();
        v["pendingCheckpoints"] = cx
            .state()
            .checkpoints
            .values()
            .filter(|cp| cp["state"] == "pending" && cp["workerId"] == id)
            .count()
            .into();
        v["sessionKnownToBroker"] = true.into();
        v["executionState"] = r["executionState"].clone();
        eligible.push(v);
    }
    if preview && p["scope"] == "worker" && eligible.is_empty() && blocked.is_empty() {
        blocked.push(json!({"workerId":p["workerId"],"code":"SUBJECT_UNKNOWN_TO_BROKER","detail":"No registered worker in scope"}));
    }
    Ok(json!({"eligible":eligible,"blocked":blocked}))
}

fn batch(
    cx: &mut Context<'_>,
    b: &Value,
    p: &Value,
    m: &Mutation<'_>,
    response: &mut Value,
) -> Results {
    let plan = plan(cx, b, p, m.actor)?;
    let mut results = vec![];
    let eligible = array(&plan["eligible"]);
    if p["preview"] == true {
        response["plan"] = plan;
        return Ok(results);
    }
    if !eligible.is_empty() {
        let result = adopt(cx, eligible, &Mutation { op: "adopt", ..*m })?;
        results.extend(array(&result["outcomes"]).iter().map(public));
        if result["committed"] != true {
            response["plan"] = plan;
            response["aborted"] = json!({"code":"ADOPTION_ABORTED","cause":results});
            return Ok(results);
        }
        cx.capture(m.actor, &result);
        response["idempotentReplay"] = result["idempotentReplay"].clone();
    }
    for blocked in array(&plan["blocked"]) {
        let code = match text(&blocked["code"]) {
            "WORKER_TERMINAL" => "WORKER_TERMINAL",
            "ALREADY_CONTROLLED" => "ALREADY_CONTROLLED",
            "SUBJECT_UNKNOWN_TO_BROKER" => "NOT_ELIGIBLE",
            _ => "LEASE_CONFLICT",
        };
        let mut r = json!({"workerId":blocked["workerId"],"code":code,"detail":blocked["detail"]});
        extend(&mut r, blocked, &["currentController", "leaseExpiresAt"]);
        results.push(r);
    }
    response["plan"] = plan;
    Ok(results)
}

fn adopt(cx: &mut Context<'_>, eligible: &[Value], m: &Mutation<'_>) -> MethodResult {
    if let Some(r) = cx.receipt(m.id, m.op)? {
        if !r["result"]["committed"].is_boolean() {
            return Err(collision(m.id, "non-batch adopt"));
        }
        return cx.replay_ownership(&r);
    }
    let now = cx.now();
    let mut candidates = vec![];
    for member in eligible {
        let prior = &cx.state().subjects[text(&member["workerId"])];
        let s = cx.expired_copy(prior, &now);
        let fail = if terminal(&s) {
            Some(outcome(&s, "WORKER_TERMINAL", None, None))
        } else if controlled(&s) {
            Some(outcome(&s, "LEASE_CONFLICT", None, Some(&conflict(&s))))
        } else if (member["via"] == "adopt"
            && matches!(text(&s["lease"]["state"]), "orphaned" | "expired"))
            || (member["via"] == "acquire" && s["lease"]["state"] == "released")
        {
            None
        } else {
            Some(outcome(&s, "NOT_ELIGIBLE", None, None))
        };
        candidates.push((prior, s, fail));
    }
    let committed = candidates.iter().all(|(_, _, fail)| fail.is_none());
    let (mut subjects, mut outcomes, mut audits) = (vec![], vec![], vec![]);
    for (prior, s, fail) in candidates {
        if !committed {
            outcomes.push(fail.unwrap_or_else(|| {
                outcome(
                    &s,
                    "NOT_ELIGIBLE",
                    None,
                    Some("atomic adoption aborted because another batch member was ineligible"),
                )
            }));
            continue;
        }
        let (next, out) = cx.with_new_controller(s, m.actor, &now, "ACQUIRED");
        audits.push(cx.audit(m, Some(prior), &next, "ACQUIRED"));
        subjects.push(next);
        outcomes.push(out);
    }
    let mut r = result(m.id, m.op, outcomes)?;
    r["committed"] = committed.into();
    let mut changes = json!({"subjects":subjects,"audits":audits});
    if committed {
        changes["liveness"] = json!([cx.connected(m.actor, &now, "atomic adopt call")]);
    }
    cx.persist(m.id, m.op, &r, changes, None)?;
    Ok(r)
}
