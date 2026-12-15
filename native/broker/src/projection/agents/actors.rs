use super::*;

/// One binding key, one controller. Never substitute a peer's primary for it.
pub(super) fn controller(binding: &Value) -> String {
    let identity = Agents::controller_identity(binding);
    text(&identity["controllerId"]).to_owned()
}

pub(super) fn allows(b: &Value, cap: &str, id: Option<&str>, cwd: Option<&str>) -> bool {
    let grant = &b["grant"];
    if !array(&grant["capabilities"]).iter().any(|c| c == cap) {
        return false;
    }
    match text(&grant["scope"]["kind"]) {
        "fleet" => true,
        "self" => id.is_some() && id == grant["subjectSessionId"].as_str(),
        "workspace" => cwd.is_some() && cwd == grant["scope"]["cwd"].as_str(),
        _ => false,
    }
}

impl Agents {
    /// Expose the same total derivation used for Fleet and lease migration.
    pub(crate) fn controller_identity(binding: &Value) -> Value {
        crate::projection::sessions::coordination::orchestrator_controller(binding)
    }

    fn binding(&self, id: &str) -> Result<Option<Value>> {
        self.shared
            .bindings
            .lock()
            .find_by_session_id(id)
            .map_err(store_error)
    }
    // Read admission for coordination and the inbox. Historical resident
    // sessions cannot borrow a successor's binding, even across a restart.
    pub(super) fn admitted(&self, id: &str, delivery: bool) -> Result<Option<Value>> {
        let binding = self.binding(id)?;
        let state = match self.shared.bindings.lock().resident_state() {
            Ok(s) => s,
            Err(e)
                if e.code() == "STRIGOI_CORRUPT_STATE"
                    && binding.as_ref().is_some_and(|b| b["kind"] != "resident") =>
            {
                return Ok(binding);
            }
            Err(e) => return Err(store_error(e)),
        };
        if state["activeBinding"]["sessionId"] == id {
            if self
                .catalog()?
                .get(id)
                .is_none_or(|r| r["generation"].as_u64().unwrap_or(1) != state["activeGeneration"])
            {
                return Err(code("STRIGOI_STALE_INCARNATION"));
            }
            if delivery {
                if state["desired"] != "enabled" {
                    return Err(code("STRIGOI_SUSPENDED"));
                }
                if state["hold"]["code"] == "continuity-evidence-unavailable" {
                    return Err(code("STRIGOI_EVIDENCE_UNAVAILABLE"));
                }
                if matches!(
                    text(&state["transition"]["phase"]),
                    "sealed" | "retiring" | "launching" | "committed" | "adopting" | "reconciling"
                ) {
                    return Err(code("STRIGOI_RECOVERING"));
                }
            }
        } else if self
            .shared
            .bindings
            .lock()
            .retention_pins()
            .map_err(store_error)?
            .contains(id)
        {
            return Err(code("STRIGOI_STALE_INCARNATION"));
        }
        Ok(binding)
    }
    pub(super) fn require_binding(&self, actor: &str) -> MethodResult {
        if let Some(b) = self.binding(actor)? {
            return Ok(b);
        }
        let description = self.describe(&json!({"actorSessionId":actor}))?;
        let status = text(&description["status"]);
        Err(RpcError::new(
            if status == "orphaned" {
                "ACTOR_BINDING_ORPHANED"
            } else {
                "ACTOR_NOT_AUTHORIZED"
            },
            format!(
                "{actor} is not a bound Cyberdeck orchestrator ({status}). {}",
                text(&description["remedy"])
            ),
        ))
    }
    pub(super) fn readable(&self, actor: &str, id: &str) -> Result<&Value> {
        let b = self.require_binding(actor)?;
        let row = self.session(id)?;
        if !allows(&b, "thread.read", None, row["cwd"].as_str()) {
            return Err(RpcError::new(
                "CAPABILITY_DENIED",
                "thread.read is outside this orchestrator's grant",
            ));
        }
        Ok(row)
    }
    pub(crate) fn describe(&self, p: &Value) -> MethodResult {
        let id = text(&p["actorSessionId"]);
        let b = self.binding(id)?;
        let row = self.catalog()?.get(id);
        if let Some(b) = b {
            let mut out = json!({"actorSessionId":id,"status":"bound","bound":true,"familyKey":b["key"],"familyHolderSessionId":b["sessionId"],"scope":b["scope"],"capabilities":b["grant"]["capabilities"]});
            if let Some(row) = row {
                extend(&mut out, row, &["executionState"])
            }
            out["remedy"] = json!(
                "No action required; this actor holds a live Cyberdeck orchestrator binding."
            );
            return Ok(out);
        }
        let Some(row) = row else {
            return Ok(
                json!({"actorSessionId":id,"status":"unknown-session","bound":false,"remedy":format!("No Cyberdeck session {id} exists in this broker. The MCP server was spawned for a session this broker does not own — relaunch the orchestrator through Cyberdeck.")}),
            );
        };
        let mut out = json!({"actorSessionId":id,"status":"unbound","bound":false});
        let key = match text(&row["orchestratorScope"]) {
            "fleet" => Some("fleet".to_owned()),
            "workspace" => Some(format!("workspace:{}", text(&row["cwd"]))),
            _ => None,
        };
        if let Some(key) = key {
            out["familyKey"] = json!(key);
            if let Some(holder) = self
                .shared
                .bindings
                .lock()
                .get(&key)
                .map_err(store_error)?
                .filter(|b| b["sessionId"] != id)
            {
                let current = text(&holder["sessionId"]);
                out["status"] = json!("orphaned");
                out["familyHolderSessionId"] = json!(current);
                extend(&mut out, row, &["executionState"]);
                out["remedy"] = json!(format!(
                    "Scope {key} is now bound to session {current}, not {id}. This server's grant was not transferred, because inheriting a successor's capabilities would widen this session's authority. Relaunch this orchestrator through Cyberdeck."
                ));
                return Ok(out);
            }
        }
        out["sessionKind"] = json!(row["kind"].as_str().unwrap_or("worker"));
        extend(&mut out, row, &["executionState"]);
        out["remedy"] = json!(format!(
            "Session {id} exists but holds no orchestrator binding. Bind it with `cyberdeck cockpit`, or run Cyberdeck tools from a session Cyberdeck launched as an orchestrator."
        ));
        Ok(out)
    }
    pub(crate) fn inspect(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let b = self.require_binding(actor)?;
        let catalog = self.catalog()?;
        if catalog.get(actor).is_none_or(|r| {
            r["kind"] != "orchestrator"
                || r["executionState"] != "active"
                || !r["exitCode"].is_null()
        }) {
            return Err(RpcError::new(
                "ACTOR_NOT_ACTIVE",
                format!("{actor} is not an active Cyberdeck orchestrator"),
            ));
        }
        let id = text(&p["targetSessionId"]);
        let denied = |outcome: &str, reason: &str| {
            Ok(json!({"outcome":outcome,"targetSessionId":id,"reason":reason}))
        };
        let Some(r) = catalog.get(id) else {
            return denied("DENIED", "Target session does not exist in this broker");
        };
        if r["kind"] != "orchestrator" {
            return denied("NOT_ORCHESTRATOR", "Target is not an orchestrator session");
        }
        if !allows(&b, "orchestrator.inspect", None, r["cwd"].as_str()) {
            return denied(
                "DENIED",
                "Target is outside this orchestrator's inspect scope",
            );
        }
        let mut target = json!({"sessionId":id,"generation":r["generation"].as_u64().unwrap_or(1),"provider":r["provider"],"executionState":r["executionState"],"truth":self.truth(r)?});
        extend(
            &mut target,
            r,
            &["attentionState", "attachmentState", "cwd"],
        );
        target["processOwnedByBroker"] = json!(false);
        target["lastObservedAt"] = r["updatedAt"].clone();
        if let Some(at) = r.get("meaningfulUpdatedAt") {
            target["lastMeaningfulActivityAt"] = at.clone()
        }
        target["lastHeartbeatAt"] = Value::Null;
        extend(&mut target, r, &["exitCode", "termination"]);
        let binding = self.binding(id)?;
        let mut info = json!({"bound":binding.is_some()});
        if let Some(b) = binding {
            extend(&mut info, &b, &["key", "createdBy"])
        }
        info["controlLease"] = Value::Null;
        let children: Vec<_> = array(&r["childIds"])
            .iter()
            .filter_map(|v| catalog.get(text(v)))
            .collect();
        let live: Vec<_> = children
            .iter()
            .filter(|r| r["exitCode"].is_null())
            .map(|r| &r["id"])
            .collect();
        Ok(
            json!({"outcome":"INSPECTED","targetSessionId":id,"target":target,"binding":info,"impact":{"childCount":children.len(),"nonTerminalChildIds":live}}),
        )
    }
}
