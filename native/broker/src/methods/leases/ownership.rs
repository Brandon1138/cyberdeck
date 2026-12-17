//! The lease state machine. Operator handoff, ordinary takeover and transfer
//! all issue credentials through the same transition.
use super::*;

pub(super) fn actor(id: &str) -> Value {
    json!({"controllerId":id,"familyId":id,"scope":{"kind":"fleet","scopeId":"local-broker"}})
}
pub(super) fn controlled(s: &Value) -> bool {
    matches!(text(&s["lease"]["state"]), "active" | "contested")
        && s["lease"].get("controller").is_some()
}
pub(super) fn terminal(s: &Value) -> bool {
    matches!(text(&s["lifecycle"]), "done" | "failed" | "stopped")
}
pub(super) fn expired(s: &Value, obs: &Value, now: &str) -> bool {
    controlled(s)
        && ((obs["state"] == "disconnected"
            && millis(now) >= millis(text(&obs["observedAt"])) + 15_000)
            || (obs.get("session").is_none()
                && millis(now) >= millis(text(&s["lease"]["expiresAt"]))))
}
pub(super) fn remove(v: &mut Value, key: &str) {
    if let Some(map) = v.as_object_mut() {
        map.shift_remove(key);
    }
}
pub(super) fn observed(s: &Value, obs: &Value, now: &str) -> Value {
    let mut s = s.clone();
    if controlled(&s) && obs.get("session").is_some() {
        let deadline = if obs["state"] == "connected" {
            millis(now) + 30_000
        } else {
            millis(text(&obs["observedAt"])) + 15_000
        };
        s["lease"]["expiresAt"] = iso(deadline).into();
    }
    if expired(&s, obs, now) {
        let lease = &mut s["lease"];
        lease["state"] = "orphaned".into();
        remove(lease, "tokenHash");
        remove(lease, "contest");
        lease["orphanedAt"] = now.into();
        lease["reason"] = "lease expired after broker-observed liveness/heartbeat deadline".into();
        s["updatedAt"] = now.into();
    }
    s
}
pub(super) fn renewed(s: &Value, now: &str) -> Value {
    let mut s = s.clone();
    s["lease"]["state"] = "active".into();
    s["lease"]["renewedAt"] = now.into();
    s["lease"]["expiresAt"] = iso(millis(now) + 30_000).into();
    remove(&mut s["lease"], "contest");
    s["updatedAt"] = now.into();
    s
}

pub(super) fn auth_message(code: &str, s: &Value) -> String {
    match code {
        "LEASE_EXPIRED" => format!(
            "lease expired; worker {} is orphaned and adoptable",
            text(&s["subjectId"])
        ),
        "LEASE_TOKEN_INVALID" => "lease token does not authenticate current controller".into(),
        _ => format!(
            "ownership lost to {}; lease version {}",
            s["lease"]["controller"]["controllerId"]
                .as_str()
                .unwrap_or("no controller"),
            num(&s["lease"]["version"])
        ),
    }
}
pub(super) fn outcome(s: &Value, code: &str, token: Option<&str>, message: Option<&str>) -> Value {
    // OwnershipMutationResultSchema parses the outcome before receipt.result
    // (z.unknown) is persisted, so token must precede currentController here.
    let lease = &s["lease"];
    let mut out = json!({"subjectId":s["subjectId"],"code":code,"leaseVersion":lease["version"]});
    if let Some(t) = token {
        out["leaseToken"] = t.into();
    }
    if let Some(c) = lease.get("controller") {
        out["currentController"] = c.clone();
    }
    out["leaseExpiresAt"] = lease["expiresAt"].clone();
    if let Some(m) = message {
        out["message"] = m.into();
    }
    out
}
pub(super) fn result(mutation: &str, op: &str, outcomes: Vec<Value>) -> MethodResult {
    params::receipt(
        "ownership",
        &json!({"mutationId":mutation,"operation":op,"idempotentReplay":false,"outcomes":outcomes}),
    )
}
pub(super) fn replay(receipt: &Value) -> MethodResult {
    let raw = &receipt["result"];
    // Unknown fields in a historical result must not flow into credentials,
    // a wire response, or the composer. Validate only the matched receipt.
    let mut result = params::receipt("ownership", raw)?;
    if let Some(committed) = raw["committed"].as_bool() {
        result["committed"] = committed.into();
    }
    if receipt["operation"] == "handoff"
        && let Some(h) = raw.get("handoff")
    {
        result["handoff"] = params::receipt("handoff", h)?;
    }
    result["idempotentReplay"] = true.into();
    Ok(result)
}
pub(super) fn conflict(s: &Value) -> String {
    format!(
        "controlled by {} until {}",
        s["lease"]["controller"]["controllerId"]
            .as_str()
            .unwrap_or("unknown"),
        text(&s["lease"]["expiresAt"])
    )
}

pub(super) struct Mutation<'a> {
    pub id: &'a str,
    pub op: &'a str,
    pub actor: &'a Value,
    pub reason: &'a str,
}
impl Context<'_> {
    pub(super) fn observation(&self, s: &Value) -> &Value {
        self.state()
            .liveness
            .get(text(&s["lease"]["controller"]["controllerId"]))
            .unwrap_or(&Value::Null)
    }
    pub(super) fn expired_copy(&self, s: &Value, now: &str) -> Value {
        observed(s, self.observation(s), now)
    }
    pub(super) fn subject(&self, id: &str) -> Option<Value> {
        self.state()
            .subjects
            .get(id)
            .map(|s| self.expired_copy(s, &self.now()))
    }
    pub(super) fn auth_code(
        &self,
        s: &Value,
        owner: &Value,
        token: &str,
        version: Option<u64>,
        now: &str,
    ) -> Option<&'static str> {
        let lease = &s["lease"];
        if expired(s, self.observation(s), now) || lease["state"] == "orphaned" {
            return Some("LEASE_EXPIRED");
        }
        if !controlled(s)
            || lease["controller"]["controllerId"] != owner["controllerId"]
            || version.is_some_and(|v| lease["version"] != v)
        {
            return Some("OWNERSHIP_LOST");
        }
        (lease["tokenHash"] != digest(token)).then_some("LEASE_TOKEN_INVALID")
    }
    pub(super) fn connected(&self, c: &Value, now: &str, reason: &str) -> Value {
        if let Some(obs) = self
            .state()
            .liveness
            .get(text(&c["controllerId"]))
            .filter(|o| o.get("session").is_some())
        {
            return obs.clone();
        }
        json!({"controller":c,"state":"connected","observedAt":now,"reason":reason})
    }
    pub(super) fn audit(
        &self,
        m: &Mutation<'_>,
        prior: Option<&Value>,
        s: &Value,
        code: &str,
    ) -> Value {
        let mut a = json!({"auditId":self.id(),"mutationId":m.id,"operation":m.op,"subjectId":s["subjectId"],"actor":m.actor,"occurredAt":self.now()});
        if let Some(old) = prior {
            if let Some(c) = old["lease"].get("controller") {
                a["priorController"] = c.clone();
            }
            a["priorLeaseState"] = old["lease"]["state"].clone();
        }
        if let Some(c) = s["lease"].get("controller") {
            a["newController"] = c.clone();
        }
        a["newLeaseState"] = s["lease"]["state"].clone();
        a["reason"] = m.reason.into();
        a["outcome"] = code.into();
        a
    }
    pub(super) fn with_new_controller(
        &self,
        mut s: Value,
        owner: &Value,
        now: &str,
        code: &str,
    ) -> (Value, Value) {
        let token = self.hooks.token();
        s["lease"] = json!({"leaseId":s["lease"]["leaseId"],"version":num(&s["lease"]["version"])+1,
            "state":"active","controller":owner,"tokenHash":digest(&token),"issuedAt":now,
            "renewedAt":now,"expiresAt":iso(millis(now)+30_000)});
        s["updatedAt"] = now.into();
        let out = outcome(&s, code, Some(&token), None);
        (s, out)
    }

    fn take_one(&self, mut s: Value, m: &Mutation<'_>, now: &str) -> (Value, Value) {
        let code = if terminal(&s) {
            "WORKER_TERMINAL"
        } else if controlled(&s) {
            if m.op == "acquire"
                && s["lease"]["controller"]["controllerId"] == m.actor["controllerId"]
            {
                return self.with_new_controller(s, m.actor, now, "ALREADY_CONTROLLED");
            }
            s["lease"]["state"] = "contested".into();
            s["lease"]["contest"] = json!({"actor":m.actor,"contestedAt":now,"reason":m.reason});
            s["updatedAt"] = now.into();
            let out = outcome(&s, "LEASE_CONFLICT", None, Some(&conflict(&s)));
            return (s, out);
        } else if (m.op == "adopt") == matches!(text(&s["lease"]["state"]), "orphaned" | "expired")
        {
            return self.with_new_controller(s, m.actor, now, "ACQUIRED");
        } else {
            "NOT_ELIGIBLE"
        };
        let out = outcome(&s, code, None, None);
        (s, out)
    }

    pub(super) fn mutate_one(
        &mut self,
        m: &Mutation<'_>,
        id: &str,
        token: Option<&str>,
        recipient: Option<&Value>,
    ) -> MethodResult {
        if let Some(r) = self.receipt(m.id, m.op)? {
            return self.replay_ownership(&r);
        }
        let prior =
            self.state().subjects.get(id).ok_or_else(|| {
                RpcError::new("SUBJECT_NOT_FOUND", format!("Subject {id} not found"))
            })?;
        let now = self.now();
        let mut s = self.expired_copy(prior, &now);
        let (s, out) = if let Some(token) = token {
            if let Some(auth) = self.auth_code(&s, m.actor, token, None, &now) {
                let code = if auth == "LEASE_EXPIRED" {
                    "ORPHANED"
                } else {
                    "OWNERSHIP_LOST"
                };
                let out = outcome(&s, code, None, Some(&auth_message(auth, &s)));
                (s, out)
            } else if let Some(target) = recipient {
                self.with_new_controller(s, target, &now, "TRANSFERRED")
            } else {
                let code = if m.op == "renew" {
                    s = renewed(&s, &now);
                    "ALREADY_CONTROLLED"
                } else {
                    let lease = &mut s["lease"];
                    lease["state"] = "released".into();
                    remove(lease, "tokenHash");
                    remove(lease, "contest");
                    lease["releasedAt"] = now.as_str().into();
                    lease["reason"] = m.reason.into();
                    s["updatedAt"] = now.as_str().into();
                    "RELEASED"
                };
                let out = outcome(&s, code, None, None);
                (s, out)
            }
        } else {
            self.take_one(s, m, &now)
        };
        let code = text(&out["code"]);
        let audit = self.audit(m, Some(prior), &s, code);
        let mut changes = json!({"subjects":[s],"audits":[audit]});
        if matches!(
            code,
            "ACQUIRED" | "ALREADY_CONTROLLED" | "TRANSFERRED" | "RELEASED"
        ) {
            changes["liveness"] = json!([self.connected(m.actor, &now, &format!("{} call", m.op))]);
        }
        let result = result(m.id, m.op, vec![out])?;
        self.persist(m.id, m.op, &result, changes, None)?;
        Ok(result)
    }
}
