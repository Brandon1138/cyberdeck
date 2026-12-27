use super::*;

/// Run after 0001, with the registry's recovered records (unlike the
/// pre-recovery records used for the migration). Session update subscriptions
/// and in-flight resident replacement belong to the runtime.
pub fn run_startup_liveness(state_dir: &Path, records: &[Value]) -> MethodResult {
    Service::standalone(state_dir, |service| {
        service.run(
            records.iter().cloned().map(Arc::new).collect(),
            observe_bindings,
        )
    })
}

/// Startup has already recovered interrupted generations. Observe the same
/// retained records used by the writable registry, never the migration input.
pub(crate) fn observe_recovered(shared: Arc<Shared>) -> MethodResult {
    let service = Service::new(shared);
    let records = service.hooks.records(&service.pages)?;
    service.run(records, observe_bindings)
}

fn observe_bindings(cx: &mut Context<'_>) -> MethodResult {
    let mut current = IndexMap::new();
    let bindings = cx.shared.bindings.lock().list().map_err(store_error)?;
    for b in &bindings {
        let id = text(&b["sessionId"]);
        let c = controller(b);
        current.insert(
            text(&c["controllerId"]).to_owned(),
            (c, id.to_owned(), b["kind"] == "resident"),
        );
    }
    let removed: Vec<_> = cx
        .state()
        .liveness
        .values()
        .filter(|o| {
            o.get("session").is_some()
                && !current.contains_key(text(&o["controller"]["controllerId"]))
        })
        .cloned()
        .collect();
    for obs in removed {
        cx.observe_session(
            &obs["controller"],
            text(&obs["session"]["sessionId"]),
            true,
            false,
        )?;
    }
    for (c, id, resident) in current.values() {
        cx.observe_session(c, id, false, *resident)?;
    }
    Ok(Value::Null)
}

/// After the binding reset fsync and attention removal,
/// pass the old binding and registry Shared under canonical binding authority.
/// Release the bindings store mutex first. An already replaced session cannot
/// disconnect its successor. Preserve a previously recorded grace deadline.
pub(crate) fn binding_removed(shared: Arc<Shared>, binding: &Value) -> MethodResult {
    let c = controller(binding);
    let id = text(&binding["sessionId"]);
    Service::new(shared).run(vec![], |cx| {
        let bindings = cx.shared.bindings.lock().list().map_err(store_error)?;
        if let Some(current) = bindings
            .iter()
            .find(|b| controller(b)["controllerId"] == c["controllerId"])
            && current["sessionId"] != id
        {
            return Ok(Value::Null);
        }
        cx.observe_session(&c, id, true, false)?;
        Ok(Value::Null)
    })
}

/// A peer can be activated before it is present in the session catalog.
pub(crate) fn binding_session(
    shared: Arc<Shared>,
    binding: &Value,
    session: Option<&Value>,
) -> MethodResult {
    let owner = controller(binding);
    let id = text(&binding["sessionId"]);
    Service::new(shared).run(session.cloned().map(Arc::new).into_iter().collect(), |cx| {
        let bindings = cx.shared.bindings.lock().list().map_err(store_error)?;
        if bindings
            .iter()
            .find(|b| controller(b)["controllerId"] == owner["controllerId"])
            .is_some_and(|b| b["sessionId"] == id)
        {
            cx.observe_session(&owner, id, false, binding["kind"] == "resident")?;
        }
        Ok(Value::Null)
    })
}

/// Explicit durable expiry. No background scan or expiry mutation on reads.
pub fn expire_leases(state_dir: &Path, mutation: &str, reason: &str) -> MethodResult {
    Service::standalone(state_dir, |service| {
        service.run(Vec::new(), |cx| cx.expire(mutation, reason))
    })
}

impl Context<'_> {
    pub(super) fn admit(&self, id: &str) -> Result<(), RpcError> {
        // Recheck identity under authority after queueing with the live permit.
        let mut store = self.shared.bindings.lock();
        let binding = store.find_by_session_id(id).map_err(store_error)?;
        let state = match store.resident_state() {
            Ok(state) => state,
            Err(e)
                if e.code() == "STRIGOI_CORRUPT_STATE"
                    && binding.as_ref().is_some_and(|b| b["kind"] != "resident") =>
            {
                return Ok(());
            }
            Err(e) => return Err(store_error(e)),
        };
        let fail = |code: &str| Err(RpcError::new(code, code));
        if state["activeBinding"]["sessionId"] != id {
            if store.retention_pins().map_err(store_error)?.contains(id)
                || array(&state["retainedSessionIds"]).iter().any(|r| r == id)
                || state["transition"]["predecessor"]["sessionId"] == id
                || state["transition"]["successor"]["sessionId"] == id
            {
                return fail("STRIGOI_STALE_INCARNATION");
            }
        } else {
            if self
                .session(id)
                .is_none_or(|r| r["generation"].as_u64().unwrap_or(1) != state["activeGeneration"])
            {
                return fail("STRIGOI_STALE_INCARNATION");
            }
            if state["desired"] != "enabled" {
                return fail("STRIGOI_SUSPENDED");
            }
            if state["hold"]["code"] == "continuity-evidence-unavailable" {
                return fail("STRIGOI_EVIDENCE_UNAVAILABLE");
            }
            if matches!(
                text(&state["transition"]["phase"]),
                "sealed" | "retiring" | "launching" | "committed" | "adopting" | "reconciling"
            ) {
                return fail("STRIGOI_RECOVERING");
            }
        }
        Ok(())
    }

    pub(super) fn observe_session(
        &mut self,
        c: &Value,
        id: &str,
        removed: bool,
        resident: bool,
    ) -> Result<(), RpcError> {
        let cid = text(&c["controllerId"]);
        let previous = self.state().liveness.get(cid).unwrap_or(&Value::Null);
        let row = self.session(id).filter(|_| !removed);
        let connected = row.is_some_and(|r| r["exitCode"].is_null()) && !resident;
        let generation = row
            .and_then(|r| r.get("generation"))
            .or_else(|| previous["session"].get("generation"))
            .cloned()
            .unwrap_or(json!(1));
        let state = if connected {
            "connected"
        } else {
            "disconnected"
        };
        let session = json!({"sessionId":id,"generation":generation});
        if previous["state"] == state && previous["session"] == session {
            return Ok(());
        }
        let reason = if connected {
            "broker-managed orchestrator session alive"
        } else if removed {
            "broker confirmed orchestrator binding removal"
        } else {
            "broker confirmed orchestrator session exit or absence"
        };
        let mutation = format!(
            "broker:orc-liveness:{id}:{generation}:{state}:{}",
            self.id()
        );
        let now = self.now();
        let observation = json!({"controller":c,"state":state,"observedAt":now,"reason":reason,"session":session});
        let mut outcomes = vec![];
        let mut changed = vec![];
        for original in self
            .state()
            .subjects
            .values()
            .filter(|s| s["lease"]["controller"]["controllerId"] == cid)
        {
            // Settle the prior observation before switching to a successor.
            let s = if previous.get("session").is_none() {
                original.clone()
            } else {
                self.expired_copy(original, &now)
            };
            let view = observed(&s, &observation, &now);
            outcomes.push(outcome(
                &view,
                if controlled(&view) {
                    "ALREADY_CONTROLLED"
                } else {
                    "ORPHANED"
                },
                None,
                None,
            ));
            if s["lease"]["state"] == "orphaned" {
                changed.push(s);
            }
        }
        let result = result(&mutation, "liveness", outcomes)?;
        self.persist(
            &mutation,
            "liveness",
            &result,
            json!({"subjects":changed,"liveness":[observation]}),
            None,
        )
    }

    pub(super) fn expire(&mut self, mutation: &str, reason: &str) -> MethodResult {
        if let Some(receipt) = self.receipt(mutation, "expire")? {
            return self.replay_ownership(&receipt);
        }
        let now = self.now();
        let m = Mutation {
            id: mutation,
            op: "expire",
            actor: &actor("cyberdeck-broker"),
            reason,
        };
        let (mut changed, mut outcomes, mut audits) = (vec![], vec![], vec![]);
        for s in self.state().subjects.values() {
            if !expired(s, self.observation(s), &now) {
                continue;
            }
            let mut lost = s.clone();
            lost["lease"]["state"] = "expired".into();
            remove(&mut lost["lease"], "tokenHash");
            remove(&mut lost["lease"], "contest");
            lost["lease"]["reason"] = reason.into();
            lost["updatedAt"] = now.as_str().into();
            let mut orphan = lost.clone();
            orphan["lease"]["state"] = "orphaned".into();
            orphan["lease"]["orphanedAt"] = now.as_str().into();
            audits.push(self.audit(&m, Some(s), &lost, "LEASE_EXPIRED"));
            audits.push(self.audit(&m, Some(&lost), &orphan, "ORPHANED"));
            outcomes.push(outcome(&orphan, "ORPHANED", None, None));
            changed.push(orphan);
        }
        let r = result(mutation, "expire", outcomes)?;
        self.persist(
            mutation,
            "expire",
            &r,
            json!({"subjects":changed,"audits":audits}),
            None,
        )?;
        Ok(r)
    }
}
