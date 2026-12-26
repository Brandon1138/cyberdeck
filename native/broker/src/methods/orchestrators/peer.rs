//! Admission and activation for agent.orchestrator.create. The Fleet
//! orchestrator.peerCreate RPC changes the primary kill switch instead.
use super::{
    replay::{created, extend},
    *,
};
use crate::store::{
    Journal,
    orchestrator_grants::{launch_grant, peer_grant_capabilities, peer_orchestrator_key},
};

pub(super) enum Admission {
    Granted(Value),
    Refused(Value),
}

fn capabilities(b: &Value) -> &[Value] {
    b["grant"]["capabilities"]
        .as_array()
        .expect("validated grant")
}

fn validate_selection(p: &Value) -> Result<(), RpcError> {
    // No provider discovery in Phase 2. Use orchestratorCatalog's fallback
    // models (Cursor's longer worker snapshot is not the Orc catalog).
    let provider = text(&p["provider"]);
    let model = text(&p["model"]);
    let effort = text(&p["effort"]);
    let supported = match provider {
        "codex" => matches!(model, "gpt-5.6-sol" | "gpt-5.6-terra"),
        "claude" => matches!(model, "sonnet" | "opus" | "fable" | "haiku"),
        "cursor" => matches!(
            model,
            "claude-fable-5-thinking-high"
                | "gpt-5.6-sol-high"
                | "claude-opus-5-thinking-high"
                | "kimi-k3-max"
        ),
        "antigravity" => matches!(
            model,
            "gemini-4-neon-high"
                | "gemini-4-neon-xhigh"
                | "gemini-4-carbon-high"
                | "gemini-4-hydrogen-high"
        ),
        _ => false,
    };
    let code = "ORCHESTRATOR_SELECTION_UNSUPPORTED";
    if !supported {
        return Err(RpcError::new(
            code,
            format!("Unsupported orchestrator selection: {provider}:{model}"),
        ));
    }
    let agy_bad_effort = provider == "antigravity"
        && !effort.is_empty()
        && (!matches!(effort, "low" | "medium" | "high" | "xhigh" | "max")
            || ["low", "medium", "high", "xhigh", "max"]
                .iter()
                .find(|s| model.ends_with(&format!("-{s}")))
                .is_some_and(|s| *s != effort));
    if (provider == "claude" && matches!(effort, "ultra" | "persistent"))
        || (provider == "cursor" && !effort.is_empty())
        || agy_bad_effort
    {
        return Err(RpcError::new(
            code,
            format!("{provider}:{model} does not support {effort} effort"),
        ));
    }
    Ok(())
}

impl<R: Runtime> Orchestrators<R> {
    fn active(&self, actor: &str) -> Result<bool, RpcError> {
        Ok(self.runtime.session(actor)?.is_some_and(|s| {
            s["kind"] == "orchestrator"
                && s["executionState"] == "active"
                && s.get("exitCode").is_some_and(Value::is_null)
        }))
    }

    pub(super) fn admission(
        &self,
        store: &mut OrchestratorStore,
        p: &Value,
    ) -> Result<Admission, RpcError> {
        let actor = text(&p["actorSessionId"]);
        let denied = |code: &str, reason: String| {
            Ok(Admission::Refused(
                json!({"outcome":"DENIED","code":code,"reason":reason}),
            ))
        };
        let Some(b) = store.find_by_session_id(actor).map_err(store_error)? else {
            return denied(
                "ACTOR_NOT_AUTHORIZED",
                format!("{actor} is not a bound Cyberdeck orchestrator"),
            );
        };
        let inactive = || {
            denied(
                "ACTOR_NOT_ACTIVE",
                format!("{actor} is not an active Cyberdeck orchestrator"),
            )
        };
        if !self.active(actor)? {
            return inactive();
        }
        if p.get("approval").is_none() {
            return Ok(Admission::Refused(json!({"outcome":"APPROVAL_REQUIRED",
                "reason":"ask the operator in your current conversation and pass their express approval verbatim as approval.quote"})));
        }
        let scope = &b["grant"]["scope"];
        let can_create = |binding: &Value| {
            binding["grant"]["capabilities"]
                .as_array()
                .is_some_and(|caps| caps.iter().any(|c| c == "orchestrator.create"))
        };
        if !can_create(&b)
            || !(scope["kind"] == "fleet"
                || (scope["kind"] == "workspace" && scope["cwd"] == p["cwd"]))
        {
            return denied("CAPABILITY_DENIED",
                "orchestrator.create is outside this orchestrator's grant; the operator can run `cyberdeck orchestrator peer-create on`".into());
        }
        let scope = &b["scope"];
        let cwd = text(&scope["cwd"]);
        let key = orchestrator_key(text(&scope["kind"]), cwd);
        if store
            .get(&key)
            .map_err(store_error)?
            .is_some_and(|primary| !can_create(&primary))
        {
            return denied("SCOPE_PEER_CREATE_OFF",
                "Peer creation is disabled for this scope by `cyberdeck orchestrator peer-create off`; the operator can run `cyberdeck orchestrator peer-create on`".into());
        }
        if scope["kind"] == "workspace" && p["scope"] == "fleet" {
            return denied(
                "SCOPE_WIDENS",
                format!(
                    "A workspace orchestrator may only create peers in its own workspace {cwd}, not fleet-wide"
                ),
            );
        }
        if !self.active(actor)? {
            return inactive();
        }
        Ok(Admission::Granted(b))
    }

    fn audit(&self, kind: &str, id: &str, data: Value) -> Result<(), RpcError> {
        Journal::new(&self.shared.ctx.state_dir)
            .append(&json!({
                "id":self.runtime.uuid(), "type":format!("orchestrator.create.{kind}"),
                "sessionId":id,"occurredAt":self.runtime.now(),"data":data
            }))
            .map_err(store_error)
    }

    fn refusal_audit(&self, p: &Value, result: &Value) -> Result<(), RpcError> {
        self.audit(
            "result",
            text(&p["actorSessionId"]),
            json!({"actorSessionId":p["actorSessionId"],
            "reason":p["reason"],"outcome":result["outcome"],"detail":result["reason"]}),
        )
    }

    pub(super) fn create(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let owner = self
            .creators
            .lock()
            .entry(actor.into())
            .or_default()
            .clone();
        let guard = owner.lock();
        let result = self.decide(p);
        drop(guard);
        let mut creators = self.creators.lock();
        if Arc::strong_count(&owner) == 2 {
            creators.remove(actor);
        }
        result
    }

    fn decide(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        // A pre-replay admission check must not pin the resident during discovery.
        if let Some(feed) = observers::feed(&self.shared) {
            feed.dispatch_preflight(actor, "orchestrator.create")?;
        } else {
            self.resident_admission(actor)?;
        }
        if let Some(result) = self.replay(p)? {
            return Ok(result);
        }
        let admission = self.admission(&mut self.shared.bindings.lock(), p)?;
        let b = match admission {
            Admission::Refused(result) => {
                if result["outcome"] == "APPROVAL_REQUIRED" {
                    self.refusal_audit(p, &result)?;
                }
                return Ok(result);
            }
            Admission::Granted(b) => b,
        };
        let depth = b["createdBy"]["depth"].as_u64().unwrap_or(0) + 1;
        let brief = p["brief"].as_str();
        if brief.is_some() && self.runtime.instructions().is_none() {
            return Ok(
                json!({"outcome":"LAUNCH_FAILED","code":"INSTRUCTION_QUEUE_UNAVAILABLE",
                "reason":"The initial brief cannot be persisted; no peer was launched"}),
            );
        }
        let mut selection = json!({});
        extend(
            &mut selection,
            p,
            &["provider", "model", "effort", "cwd", "scope", "projectRoot"],
        );
        let mut data = json!({"actorSessionId":actor,"reason":p["reason"],"selection":selection});
        extend(&mut data, p, &["name", "mutationId"]);
        data["capabilities"] = Value::Array(peer_grant_capabilities(capabilities(&b)));
        data["approval"] = p["approval"].clone();
        data["depth"] = depth.into();
        data["briefRequested"] = brief.is_some().into();
        self.audit("requested", actor, data)?;
        if let Admission::Refused(result) = self.admission(&mut self.shared.bindings.lock(), p)? {
            return Ok(result);
        }
        let instruction = brief.map(|_| self.runtime.uuid());
        let mut result = match self.launch(p, depth, instruction.as_deref()) {
            Ok((binding, session)) => created(&binding, Some(&session), p, false),
            Err(error) => {
                let outcome = match error.code.as_str() {
                    "ORCHESTRATOR_SELECTION_UNSUPPORTED" | "ORCHESTRATOR_PROVIDER_UNSUPPORTED" => {
                        "SELECTION_UNSUPPORTED"
                    }
                    _ => "LAUNCH_FAILED",
                };
                let mut failed = json!({"outcome":outcome,"reason":error.message});
                if !error.code.is_empty() {
                    failed["code"] = error.code.into();
                }
                self.refusal_audit(p, &failed)?;
                failed
            }
        };
        // Durable replay is already possible. Reporting must never turn a
        // running peer into a retryable launch failure.
        let receipt = instruction
            .as_deref()
            .filter(|_| result["outcome"] == "CREATED");
        self.record(p, &result, receipt);
        if result["outcome"] == "CREATED" {
            if let Some(id) = &instruction {
                let target = text(&result["sessionId"]);
                if p["provider"] == "cursor"
                    && let Some(queue) = self.runtime.instructions()
                    && let Err(error) = queue.flush(target)
                {
                    result["warnings"] = json!([format!("Initial queue flush failed: {error}")]);
                }
                result["brief"] = self.brief_state(text(&result["sessionId"]), id);
            }
            let data = json!({
                "actorSessionId":actor,"targetSessionId":result["sessionId"],
                "bindingKey":result["bindingKey"],"reason":p["reason"],
                "outcome":"CREATED","brief":result["brief"]["delivery"]
            });
            if let Err(error) = self.audit("result", text(&result["sessionId"]), data) {
                let warning = format!("The create result could not be journaled: {error}");
                result["warnings"]
                    .as_array_mut()
                    .expect("warnings")
                    .push(warning.into());
            }
            if receipt.is_some() || result["warnings"] != json!([]) {
                self.record(p, &result, receipt);
            }
        }
        Ok(result)
    }

    fn launch(
        &self,
        p: &Value,
        depth: u64,
        instruction: Option<&str>,
    ) -> Result<(Value, Value), RpcError> {
        // All other manager fields already passed the same schemas in the
        // request and creator binding. Only depth is derived after parsing.
        if depth > jsjson::MAX_SAFE_INTEGER {
            let max = jsjson::MAX_SAFE_INTEGER;
            let issue = json!({"code":"too_big","maximum":max,
                "note":"Integers must be within the safe integer range.",
                "origin":"int","inclusive":true,"path":["createdBy","depth"],
                "message":format!("Too big: expected int to be <={max}")});
            return Err(RpcError::new(
                "",
                jsjson::pretty(&[issue]).map_err(internal)?,
            ));
        }
        if let Some(result) = self.runtime.launch_peer(p, depth, instruction) {
            return result;
        }
        validate_selection(p)?;
        let session = self.runtime.prepare(p)?;
        let actor = text(&p["actorSessionId"]);
        let feed = observers::feed(&self.shared);
        let mut prepared = false;
        let mut activate = || {
            OrchestratorStore::with_binding_authority(&self.shared.ctx.state_dir, || {
                self.activate(p, depth, &session, instruction, &mut prepared)
            })
            .map_err(store_error)?
        };
        let binding = if let Some(feed) = &feed {
            feed.admitted(actor, activate)
        } else {
            self.resident_admission(actor)?;
            activate()
        };
        if binding.is_err()
            && prepared
            && let Some(queue) = self.runtime.instructions()
        {
            // The permit and binding authority are released before delivery.
            let _ = queue.flush(text(&session["id"]));
        }
        Ok((binding?, session))
    }

    fn activate(
        &self,
        p: &Value,
        depth: u64,
        session: &Value,
        instruction: Option<&str>,
        prepared: &mut bool,
    ) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let creator = match self.admission(&mut self.shared.bindings.lock(), p)? {
            Admission::Granted(b) => b,
            Admission::Refused(r) => {
                return Err(RpcError::new(
                    text(r.get("code").unwrap_or(&r["outcome"])),
                    text(&r["reason"]),
                ));
            }
        };
        let id = text(&session["id"]);
        let key = peer_orchestrator_key(&orchestrator_key(text(&p["scope"]), text(&p["cwd"])), id);
        let mut scope = json!({"kind":p["scope"]});
        if p["scope"] == "workspace" {
            scope["cwd"] = p["cwd"].clone();
        }
        let sandbox = if matches!(text(&p["provider"]), "cursor" | "antigravity" | "grok") {
            "read-only"
        } else {
            "workspace-write"
        };
        let now = self.runtime.now();
        let mut binding = json!({"key":key,"kind":"peer","sessionId":id,"provider":p["provider"],
                "cwd":p["cwd"],"sandbox":sandbox,"scope":scope});
        extend(&mut binding, p, &["model", "effort"]);
        binding["grant"] = launch_grant(id, &scope, Some(capabilities(&creator)));
        binding["createdAt"] = now.clone().into();
        binding["updatedAt"] = now.into();
        binding["createdBy"] = json!({"sessionId":actor,"approval":p["approval"],"depth":depth});
        extend(&mut binding["createdBy"], p, &["mutationId"]);
        if let Some(id) = instruction {
            binding["initialInstructionId"] = id.into();
        }
        let published = self
            .shared
            .bindings
            .lock()
            .put(&binding)
            .map_err(store_error);
        let activated = published.and_then(|_| {
            self.shared.invalidate(Cache::Catalog);
            self.binding_session(&binding, Some(session))?;
            if let Some(id) = instruction {
                let queue = self
                    .runtime
                    .instructions()
                    .ok_or_else(|| internal("Instruction queue unavailable"))?;
                queue.prepare_launch(
                    actor,
                    session,
                    text(&p["brief"]),
                    id,
                    matches!(
                        text(&p["provider"]),
                        "claude" | "codex" | "antigravity" | "grok"
                    ),
                )?;
                *prepared = true;
            }
            self.runtime.spawn(session, &binding)
        });
        if let Err(error) = activated {
            let observed = self.binding_session(&binding, None);
            if let Err(cleanup) = self.shared.bindings.lock().reset(&key, &self.runtime.now()) {
                // addCleanupContext throws a fresh plain Error, losing the
                // original launch code even when that error was coded.
                return Err(RpcError::new(
                    "",
                    format!(
                        "{error}; cleanup also failed to restore the orchestrator binding for {key}: {cleanup}"
                    ),
                ));
            } else {
                self.shared.invalidate(Cache::Catalog);
            }
            observed?;
            return Err(error);
        }
        Ok(binding)
    }

    fn resident_admission(&self, actor: &str) -> Result<(), RpcError> {
        let mut store = self.shared.bindings.lock();
        let binding = store.find_by_session_id(actor).map_err(store_error)?;
        let state = match store.resident_state() {
            Err(e)
                if e.code() == "STRIGOI_CORRUPT_STATE"
                    && binding.is_some_and(|b| b["kind"] != "resident") =>
            {
                return Ok(());
            }
            result => result.map_err(store_error)?,
        };
        let deny = |code: &str| Err(RpcError::new(code, code));
        if state["activeBinding"]["sessionId"] != actor {
            if store.retention_pins().map_err(store_error)?.contains(actor) {
                return deny("STRIGOI_STALE_INCARNATION");
            }
            return Ok(());
        }
        if self
            .runtime
            .session(actor)?
            .is_none_or(|s| s["generation"].as_u64().unwrap_or(1) != state["activeGeneration"])
        {
            return deny("STRIGOI_STALE_INCARNATION");
        }
        if self.runtime.resident_frozen(
            actor,
            state["incarnation"].as_u64().expect("resident incarnation"),
            state["activeGeneration"]
                .as_u64()
                .expect("active resident generation"),
        ) {
            return deny("STRIGOI_FROZEN");
        }
        if state["desired"] != "enabled" {
            return deny("STRIGOI_SUSPENDED");
        }
        if state["hold"]["code"] == "continuity-evidence-unavailable" {
            return deny("STRIGOI_EVIDENCE_UNAVAILABLE");
        }
        if matches!(
            state["transition"]["phase"].as_str(),
            Some("sealed" | "retiring" | "launching" | "committed" | "adopting" | "reconciling")
        ) {
            return deny("STRIGOI_RECOVERING");
        }
        Ok(())
    }
}
