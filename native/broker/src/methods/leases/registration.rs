use super::*;
use store::coordination::{LegacyWorkerCoordination, migrate_legacy_worker_sessions};

/// Call after registry recovery, with the retained original (pre-interruption)
/// catalog entries, before session liveness and before exposing the registry.
pub fn run_startup_migration(state_dir: &Path, sessions: &[Value]) -> MethodResult {
    Service::standalone(state_dir, |service| {
        service.run(Vec::new(), |cx| migrate(cx, sessions))
    })
}

/// Broker startup: migrate through the registry's shared writer session so
/// the following liveness pass and lease methods reuse its validated replay.
pub(crate) fn run_startup_migration_on(
    shared: std::sync::Arc<crate::projection::shared::Shared>,
    sessions: &[Value],
) -> MethodResult {
    Service::new(shared).run(Vec::new(), |cx| migrate(cx, sessions))
}

pub(super) fn migrate(cx: &mut Context<'_>, sessions: &[Value]) -> MethodResult {
    // The existing migration port borrows get_subject(). Only expired copies
    // change the migration's orphan counter. Keep those observations local.
    let now = cx.now();
    let expired = cx
        .state()
        .subjects
        .iter()
        .filter(|(_, s)| super::expired(s, cx.observation(s), &now))
        .map(|(id, s)| (id.clone(), cx.expired_copy(s, &now)))
        .collect();
    let mut migration = Migration {
        cx,
        expired,
        error: None,
    };
    migrate_legacy_worker_sessions(sessions, &mut migration)
        .map_err(|e| migration.error.unwrap_or_else(|| store_error(e)))
}
struct Migration<'a, 'b> {
    cx: &'a mut Context<'b>,
    expired: HashMap<String, Value>,
    error: Option<RpcError>,
}
impl LegacyWorkerCoordination for Migration<'_, '_> {
    fn get_subject(&self, id: &str) -> Option<&Value> {
        self.expired
            .get(id)
            .or_else(|| self.cx.state().subjects.get(id))
    }
    fn resolve_stable_controller(
        &mut self,
        parent: &str,
        _: &Value,
    ) -> store::Result<Option<Value>> {
        Ok(self
            .cx
            .shared
            .bindings
            .lock()
            .find_by_session_id(parent)?
            .as_ref()
            .map(controller))
    }
    fn register_subject(&mut self, input: Value) -> store::Result<Value> {
        self.cx.register(&input).map_err(|err| {
            self.error = Some(err);
            store::StoreError::Invalid("REGISTRATION_FAILED")
        })
    }
}

pub(super) fn lifecycle(r: &Value) -> &'static str {
    if !r["exitCode"].is_null() {
        return match text(&r["executionState"]) {
            "cancelled" => "stopped",
            "errored" | "failed" => "failed",
            _ if r["exitCode"] == 0 => "done",
            _ => "failed",
        };
    }
    if r["executionState"] == "starting" {
        "launching"
    } else if r["attentionState"] == "needs-input" {
        "waiting"
    } else {
        "working"
    }
}

pub(super) fn input_for(r: &Value, creator: Option<&Value>) -> Value {
    let id = text(&r["id"]);
    let mut origin = json!({"creatorControllerId":creator.and_then(|c|c["controllerId"].as_str()).unwrap_or("legacy-unresolved")});
    if let Some(parent) = r.get("parentSessionId") {
        origin["creatorSessionId"] = parent.clone();
    }
    origin["taskId"] = id.into();
    origin["threadId"] = id.into();
    origin["createdAt"] = r["createdAt"].clone();
    let mut resources = json!({"sessionId":id,"transcriptRef":format!("thread:{id}"),"resultStateRef":format!("session:{id}"),"eventStreamId":format!("worker:{id}")});
    if let Some(cwd) = r.get("cwd") {
        resources["worktreePath"] = cwd.clone();
    }
    json!({"subjectId":id,"subjectKind":"worker","origin":origin,"lifecycle":lifecycle(r),"resources":resources})
}

impl Context<'_> {
    pub(super) fn new_subject(&self, input: &Value, now: &str, token: Option<&str>) -> Value {
        let mut lease = json!({"leaseId":self.id(),"version":1,"state":"orphaned","issuedAt":now,"renewedAt":now,"expiresAt":now});
        if let Some(t) = token {
            lease["state"] = "active".into();
            lease["controller"] = input["controller"].clone();
            lease["tokenHash"] = digest(t).into();
            lease["expiresAt"] = iso(millis(now) + 30_000).into();
        } else {
            lease["orphanedAt"] = now.into();
            lease["reason"] = input["reason"].clone();
        }
        let mut s = json!({"schemaVersion":1,"subjectId":input["subjectId"],"subjectKind":"worker","origin":input["origin"],
            "lifecycle":input["lifecycle"],"resources":input["resources"],"lease":lease,"decisionGate":{"state":"none"},"updatedAt":now});
        if s["resources"]["worktreePath"].is_null() {
            remove(&mut s["resources"], "worktreePath");
        }
        s
    }

    pub(super) fn register(&mut self, input: &Value) -> MethodResult {
        let id = text(&input["subjectId"]);
        let m = Mutation {
            id: text(&input["mutationId"]),
            op: "register",
            actor: &input["actor"],
            reason: text(&input["reason"]),
        };
        let hash = hash_json(&json!({"budget":null,"subjectId":id}))?;
        if let Some(receipt) = self.receipt(m.id, m.op)? {
            if receipt.get("requestHash").is_some_and(|h| h != &hash) {
                return Err(collision(m.id, "a different register request"));
            }
            return self.replay_ownership(&receipt);
        }
        let owner = input.get("controller");
        let mut changes = json!({});
        let out = if let Some(existing) = self.state().subjects.get(id) {
            if existing["origin"] != input["origin"] {
                return Err(RpcError::new(
                    "IMMUTABLE_ORIGIN_MISMATCH",
                    format!("Subject {id} origin cannot change"),
                ));
            }
            let code = if existing["lease"]["controller"]["controllerId"]
                == input["controller"]["controllerId"]
            {
                "ALREADY_CONTROLLED"
            } else {
                "NOT_ELIGIBLE"
            };
            outcome(existing, code, None, None)
        } else {
            let now = self.now();
            let token = owner.map(|_| self.hooks.token());
            let s = self.new_subject(input, &now, token.as_deref());
            let code = if owner.is_some() {
                "ACQUIRED"
            } else {
                "ORPHANED"
            };
            let out = outcome(&s, code, token.as_deref(), None);
            changes = json!({"subjects":[s],"audits":[self.audit(&m,None,&s,code)]});
            if let Some(c) = owner {
                changes["liveness"] = json!([self.connected(c, &now, "subject registration")]);
            }
            out
        };
        let r = result(m.id, m.op, vec![out])?;
        self.persist(m.id, m.op, &r, changes, Some(&hash))?;
        Ok(r)
    }
    pub(super) fn register_for_control(
        &mut self,
        id: &str,
        c: &Value,
        reason: &str,
    ) -> Result<(), RpcError> {
        let Some(record) = self.session(id) else {
            return Ok(());
        };
        let creator = self.parent_controller(record)?;
        let mut input = input_for(record, creator.as_ref());
        input["mutationId"] = format!("worker-control:register:{id}").into();
        input["actor"] = c.clone();
        if creator
            .as_ref()
            .is_some_and(|v| v["controllerId"] == c["controllerId"])
        {
            input["controller"] = c.clone();
            input["reason"] = reason.into();
        } else {
            input["reason"] =
                "worker registered without proven creator identity; adoptable rather than granted"
                    .into();
        }
        let r = self.register(&input)?;
        self.capture(c, &r);
        Ok(())
    }

    pub(super) fn reconcile(&mut self, id: &str, handoff: bool) -> Result<(), RpcError> {
        let Some(original) = self.state().subjects.get(id) else {
            return Ok(());
        };
        let Some(row) = self.session(id) else {
            return Ok(());
        };
        let observed = lifecycle(row);
        let live = row["exitCode"].is_null();
        if (live && (handoff || !terminal(original))) || original["lifecycle"] == observed {
            return Ok(());
        }
        let source = if handoff { "handoff" } else { "broker" };
        let reason = if live {
            "broker registry still owns a live process".into()
        } else {
            format!("broker registry observed process exit {}", row["exitCode"])
        };
        let mut next = original.clone();
        next["lifecycle"] = observed.into();
        next["updatedAt"] = self.now().into();
        let m = Mutation {
            id: &format!("{source}:lifecycle:{id}:{}", self.id()),
            op: "lifecycle",
            actor: &actor("cyberdeck-broker"),
            reason: &reason,
        };
        let audit = self.audit(&m, Some(original), &next, "RECONCILED");
        self.commit(json!({"subjects":[next],"audits":[audit]}))?;
        self.local
            .effects
            .push(observers::Effect::Subject(id.into()));
        Ok(())
    }
}
