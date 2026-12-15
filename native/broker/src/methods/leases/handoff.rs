use super::*;

pub(super) fn acknowledge(cx: &mut Context<'_>, p: &Value) -> MethodResult {
    let c = controller(&cx.require_binding(text(&p["actorSessionId"]))?);
    let cid = text(&c["controllerId"]);
    // The public page has exactly one ID. A lost acknowledgement reply
    // returns the same terminal ID without another append.
    let id = text(&p["acknowledgeHandoffIds"][0]);
    let mut record = cx
        .state()
        .handoffs
        .get(id)
        .filter(|h| h["recipient"]["controllerId"] == cid)
        .cloned()
        .ok_or_else(|| {
            RpcError::new(
                "HANDOFF_NOT_FOUND",
                format!("handoff {id} is not pending for controller {cid}"),
            )
        })?;
    if record["state"] == "pending" {
        record["state"] = "acknowledged".into();
        record["acknowledgedAt"] = cx.now().into();
        cx.commit(json!({"handoffs":[record]}))?;
    }
    Ok(json!([id]))
}

pub(super) fn transfer(cx: &mut Context<'_>, p: &Value) -> MethodResult {
    let id = text(&p["recipientSessionId"]);
    let b = cx.binding(id)?.ok_or_else(|| {
        RpcError::new("RECIPIENT_UNBOUND", format!(
            "Session {id} holds no orchestrator binding, so it has no controller identity to receive a lease"
        ))
    })?;
    if !cx.session(id).is_some_and(|r| {
        r["kind"] == "orchestrator"
            && r["exitCode"].is_null()
            && matches!(text(&r["executionState"]), "active" | "starting")
    }) {
        return Err(RpcError::new(
            "RECIPIENT_NOT_LIVE",
            format!(
                "Orchestrator {id} is not running; a handoff to it would strand every worker it names"
            ),
        ));
    }
    if array(&p["workerIds"]).iter().any(|w| w == id) {
        return Err(RpcError::new(
            "RECIPIENT_IS_TARGET",
            "An orchestrator cannot be handed off to itself",
        ));
    }
    let recipient = controller(&b);
    let mut seen = HashSet::new();
    let mut refused = vec![];
    let mut outside = vec![];
    let mut members = vec![];
    for worker in array(&p["workerIds"]).iter().map(text) {
        let block =
            |code: &str, detail: &str| json!({"workerId":worker,"code":code,"detail":detail});
        if !seen.insert(worker) {
            refused.push(block("DUPLICATE", "Worker named twice in one handoff"));
            continue;
        }
        let session = cx.session(worker);
        let subject = cx.state().subjects.get(worker);
        if session.is_some_and(|r| r["kind"] == "orchestrator") {
            refused.push(block(
                "NOT_A_WORKER",
                "An orchestrator is a controller, not a worker to be handed off",
            ));
            continue;
        }
        if session.is_none() && subject.is_none() {
            refused.push(block(
                "WORKER_UNKNOWN",
                "The broker holds neither a session nor a lease record for this worker",
            ));
            continue;
        }
        if let Some(r) = session.filter(|r| !r["exitCode"].is_null()) {
            refused.push(block(
                "WORKER_TERMINAL",
                &format!(
                    "The broker registry observed this worker exit with code {}",
                    r["exitCode"]
                ),
            ));
            cx.reconcile(worker, true)?;
            continue;
        }
        if !cx.allows(&b, worker, subject.unwrap_or(&Value::Null)) {
            outside.push(worker);
        }
        let mut member = json!({"subjectId":worker});
        if let Some(r) = session {
            extend(&mut member, r, &["name"]);
            if subject.is_none() {
                member["register"] = registration::input_for(r, None);
            }
        }
        members.push(member);
    }
    if !outside.is_empty() {
        let scope = &b["grant"]["scope"];
        let label = match text(&scope["kind"]) {
            "fleet" => "fleet".into(),
            "self" => "self".into(),
            _ => format!("workspace:{}", text(&scope["cwd"])),
        };
        return Err(RpcError::new(
            "RECIPIENT_SCOPE_VIOLATION",
            format!(
                "Workers {} are outside recipient grant scope {label}",
                outside.join(", ")
            ),
        ));
    }
    let blocked = |blocked: Vec<Value>| {
        json!({"committed":false,"recipientSessionId":id,"recipientControllerId":recipient["controllerId"],
        "directive":p["directive"],"transferred":[],"blocked":blocked,"delivery":"not-attempted"})
    };
    if !refused.is_empty() {
        return Ok(blocked(refused));
    }
    let mutation = p["mutationId"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("handoff:{}", cx.id()));
    let m = Mutation {
        id: &mutation,
        op: "handoff",
        actor: &actor("cyberdeck-operator"),
        reason: text(&p["reason"]),
    };
    let result = batch(cx, &m, &recipient, p, &members)?;
    let outcomes = array(&result["outcomes"]);
    let record = &result["handoff"];
    if result["committed"] != true || record.is_null() {
        return Ok(blocked(
            outcomes
                .iter()
                .map(|o| {
                    let code = if o["code"] == "WORKER_TERMINAL" {
                        "WORKER_TERMINAL"
                    } else {
                        "NOT_ELIGIBLE"
                    };
                    let detail = o["message"].as_str().map(str::to_owned).unwrap_or_else(|| {
                        format!(
                            "Lease substrate refused the handoff with {}",
                            text(&o["code"])
                        )
                    });
                    json!({"workerId":o["subjectId"],"code":code,"detail":detail})
                })
                .collect(),
        ));
    }

    // P2-MERGE(p2-notify): after fsync, observe committed handoff input and
    // result (including handoffId, recipient and manifest), dedupe replays by
    // handoffId, update notices. Observer errors cannot undo the lease change.
    cx.capture(&recipient, &result);
    let transfers: Vec<_> = outcomes
        .iter()
        .map(|o| {
            let mut item = json!({"workerId":o["subjectId"],"code":o["code"]});
            if let Some(prior) = array(&record["manifest"])
                .iter()
                .find(|e| e["workerId"] == o["subjectId"])
            {
                extend(&mut item, prior, &["priorControllerId"]);
            }
            item
        })
        .collect();
    // The private handoff field is consumed by the post-commit delivery hook.
    Ok(
        json!({"committed":true,"recipientSessionId":id,"recipientControllerId":recipient["controllerId"],
        "handoffId":record["handoffId"],"directive":p["directive"],"transferred":transfers,"blocked":[],"handoff":record}),
    )
}

fn request_hash(
    m: &Mutation<'_>,
    recipient: &Value,
    p: &Value,
    members: &[Value],
    legacy: bool,
) -> Result<String, RpcError> {
    let members: Vec<_> = members
        .iter()
        .map(|member| {
            if legacy {
                json!({"name":member["name"],"subjectId":member["subjectId"]})
            } else {
                member["subjectId"].clone()
            }
        })
        .collect();
    let mut payload = json!({"actor":m.actor,"recipient":recipient,"recipientSessionId":p["recipientSessionId"],
        "directive":p["directive"],"members":members,"reason":m.reason,"handoffId":null});
    // Keys here are entirely schema-owned ASCII names. Member order matters.
    payload.sort_all_objects();
    hash_json(&payload)
}

fn batch(
    cx: &mut Context<'_>,
    m: &Mutation<'_>,
    recipient: &Value,
    p: &Value,
    members: &[Value],
) -> MethodResult {
    let hash = request_hash(m, recipient, p, members, false)?;
    if let Some(r) = cx.receipt(m.id, "handoff")? {
        if r["requestHash"] != hash
            && r["requestHash"] != request_hash(m, recipient, p, members, true)?
        {
            return Err(collision(m.id, "a different handoff request"));
        }
        if !r["result"]["committed"].is_boolean() {
            return Err(collision(m.id, "a non-handoff mutation"));
        }
        return replay(&r);
    }
    let now = cx.now();
    // Check registry exits again at the point of the atomic ownership
    // decision. An exit during admission aborts every transfer, including
    // a manual worker whose temporary registration was never published.
    let fresh = cx.hooks.records(cx.shared)?;
    let exited: HashSet<_> = fresh
        .iter()
        .filter(|r| !r["exitCode"].is_null())
        .map(|r| text(&r["id"]))
        .collect();
    let mut candidates = vec![];
    for member in members {
        let id = text(&member["subjectId"]);
        let prior = cx.state().subjects.get(id);
        let current = match prior {
            Some(s) => cx.expired_copy(s, &now),
            None => {
                let mut input = member["register"].clone();
                input["reason"] = "registered by directed handoff".into();
                cx.new_subject(&input, &now, None)
            }
        };
        let failure = if current["subjectKind"] != "worker" {
            Some(outcome(
                &current,
                "NOT_ELIGIBLE",
                None,
                Some(
                    "only workers can be handed off; an orchestrator is a controller, not a subject of one",
                ),
            ))
        } else if terminal(&current) || exited.contains(id) {
            Some(outcome(&current, "WORKER_TERMINAL", None, None))
        } else {
            None
        };
        candidates.push((member, prior, current, failure));
    }
    let committed = candidates.iter().all(|(_, _, _, f)| f.is_none());
    let (mut subjects, mut outcomes, mut audits, mut manifest) = (vec![], vec![], vec![], vec![]);
    for (member, prior, current, failure) in candidates {
        if !committed {
            outcomes.push(failure.unwrap_or_else(|| {
                outcome(
                    &current,
                    "NOT_ELIGIBLE",
                    None,
                    Some("directed handoff aborted because another batch member was ineligible"),
                )
            }));
            continue;
        }
        let code = if prior.is_none() {
            "ACQUIRED"
        } else if current["lease"]["controller"]["controllerId"] == recipient["controllerId"] {
            "ALREADY_CONTROLLED"
        } else {
            "TRANSFERRED"
        };
        let mut entry =
            json!({"workerId":current["subjectId"],"taskId":current["origin"]["taskId"]});
        extend(&mut entry, &current["origin"], &["waveId"]);
        extend(&mut entry, member, &["name"]);
        extend(&mut entry, &current["resources"], &["worktreePath"]);
        entry["lifecycle"] = current["lifecycle"].clone();
        if let Some(c) = prior.and_then(|s| s["lease"].get("controller")) {
            entry["priorControllerId"] = c["controllerId"].clone();
        }
        let (next, out) = cx.with_new_controller(current, recipient, &now, code);
        audits.push(cx.audit(m, prior, &next, code));
        manifest.push(entry);
        outcomes.push(out);
        subjects.push(next);
    }
    let mut r = result(m.id, "handoff", outcomes)?;
    r["committed"] = committed.into();
    let mut changes = json!({"subjects":subjects,"audits":audits});
    if committed {
        let h = json!({"schemaVersion":1,"handoffId":cx.id(),"recipient":recipient,
            "recipientSessionId":p["recipientSessionId"],"issuedBy":m.actor,"directive":p["directive"],
            "manifest":manifest,"issuedAt":now,"state":"pending"});
        let h = params::receipt("handoff", &h)?;
        changes["liveness"] = json!([cx.connected(recipient, &now, "directed worker handoff")]);
        changes["handoffs"] = json!([h]);
        r["handoff"] = h;
    }
    cx.persist(m.id, "handoff", &r, changes, Some(&hash))?;
    Ok(r)
}
