use super::{
    Cache, FleetReply, LaunchInstructions, Orchestrators, Runtime, peer::Admission, store_error,
};
use crate::{
    methods::agents::{catalog::CONTRACT, launch::Hook, live::*, policy},
    store::orchestrator_grants::{
        launch_grant, orchestrator_key, peer_grant_capabilities, peer_orchestrator_key,
    },
};
use serde_json::value::RawValue;

pub(crate) fn register_peer(registry: &mut MethodRegistry, live: Arc<Live>) {
    let model = Arc::new(Orchestrators::from_shared(live.shared.clone(), live));
    registry.register("agent.orchestrator.create", move |_, p: Box<RawValue>| {
        let model = model.clone();
        async move {
            writers::spawn(move || {
                model
                    .call("agent.orchestrator.create", &p)
                    .map(|result| (jsjson::Document(result), FleetReply(model.shared.clone())))
            })
            .await
            .map_err(internal)?
            .map(|(r, _)| r.into_value())
        }
    });
}

impl LaunchInstructions for Arc<Live> {
    fn prepare_launch(
        &self,
        actor: &str,
        target: &Value,
        message: &str,
        id: &str,
        native: bool,
    ) -> Result<(), RpcError> {
        self.feed
            .prepare_launch(actor, target, message, id, native)
            .map(drop)
    }
    fn flush(&self, id: &str) -> Result<(), RpcError> {
        self.feed.flush_instructions(id).map(drop)
    }
    fn receipt(&self, target: &str, id: &str) -> Result<Option<Value>, RpcError> {
        Ok(self
            .feed
            .mailbox(target)?
            .into_iter()
            .find(|r| r["id"] == id))
    }
}
impl Runtime for Arc<Live> {
    fn instructions(&self) -> Option<&dyn LaunchInstructions> {
        Some(self)
    }
    fn session(&self, id: &str) -> Result<Option<Arc<Value>>, RpcError> {
        Ok(self.get(id).map(Arc::new))
    }
    fn launch_peer(
        &self,
        p: &Value,
        depth: u64,
        instruction: Option<&str>,
    ) -> Option<Result<(Value, Value), RpcError>> {
        Some(
            self.launch_bound(p, true, Some(depth), instruction, None)
                .map(|mut answer| (answer["binding"].take(), answer["session"].take())),
        )
    }
}
fn scope(p: &Value) -> Value {
    if p["scope"] == "fleet" {
        json!({"kind":"fleet"})
    } else {
        json!({"kind":"workspace","cwd":p["cwd"]})
    }
}
fn supported(provider: &str) -> Result<(), RpcError> {
    if matches!(
        provider,
        "claude" | "codex" | "cursor" | "antigravity" | "grok"
    ) {
        Ok(())
    } else {
        Err(RpcError::new(
            "ORCHESTRATOR_PROVIDER_UNSUPPORTED",
            format!(
                "Orchestrator provider {provider} cannot receive the Cyberdeck MCP server; its adapter has no supported MCP surface"
            ),
        ))
    }
}
impl Live {
    pub(crate) fn manage(self: &Arc<Self>, name: &str, p: &Value) -> MethodResult {
        if name == "orchestrator.create" {
            return self.launch_bound(p, true, None, None, None);
        }
        let _primary = self.bind.blocking_lock();
        let key = orchestrator_key(text(&p["scope"]), text(&p["cwd"]));
        let existing = self.shared.bindings.lock().get(&key).map_err(store_error)?;
        let get = name == "orchestrator.get";
        if let Some(provider) = p["provider"].as_str() {
            supported(provider)?
        }
        if let Some(binding) = &existing {
            let id = text(&binding["sessionId"]);
            let same = p.get("provider").is_none()
                || ["provider", "model", "effort"]
                    .iter()
                    .all(|k| binding.get(*k) == p.get(*k));
            if same {
                supported(text(&binding["provider"]))?;
                if let Some(record) = self.get(id) {
                    let session =
                        if matches!(text(&record["executionState"]), "active" | "starting") {
                            Some(record)
                        } else {
                            match block(self.core.resume(id)) {
                                Ok(s) => Some(s),
                                Err(e)
                                    if matches!(
                                        e.code,
                                        "SESSION_NOT_FOUND" | "SESSION_RESUME_UNAVAILABLE"
                                    ) =>
                                {
                                    None
                                }
                                Err(e) => return Err(rpc(e)),
                            }
                        };
                    if let Some(session) = session {
                        return Ok(json!({"binding":binding,"session":session,"created":false}));
                    }
                }
                if !get && p.get("provider").is_none() {
                    return Err(RpcError::new(
                        "ORCHESTRATOR_REBIND_REQUIRED",
                        "The configured orchestrator is not owned by this broker; choose its provider again",
                    ));
                }
            } else if self
                .get(id)
                .is_some_and(|r| matches!(text(&r["executionState"]), "active" | "starting"))
            {
                return Err(RpcError::new(
                    "ORCHESTRATOR_ACTIVE_REBIND_REFUSED",
                    format!("Orchestrator {id} is active; stop it before rebinding this scope"),
                ));
            }
        }
        if get {
            return Ok(Value::Null);
        }
        if p.get("provider").is_none() {
            return Err(RpcError::new(
                "ORCHESTRATOR_PROVIDER_REQUIRED",
                "No orchestrator is configured for this scope; name an explicit provider",
            ));
        }
        self.launch_bound(p, false, None, None, existing)
    }

    fn creator(self: &Arc<Self>, p: &Value) -> MethodResult {
        let policy = Orchestrators::from_shared(self.shared.clone(), self.clone());
        let admission = policy.admission(&mut self.shared.bindings.lock(), p)?;
        match admission {
            Admission::Granted(b) => Ok(b),
            Admission::Refused(r) => Err(RpcError::new(
                text(r.get("code").unwrap_or(&r["outcome"])),
                text(&r["reason"]),
            )),
        }
    }

    pub(crate) fn prepare_orchestrator(&self, p: &Value, creator: Option<&Value>) -> MethodResult {
        let provider = text(&p["provider"]);
        supported(provider)?;
        let mut req = json!({});
        copy(
            &mut req,
            p,
            &[
                "projectRoot",
                "provider",
                "model",
                "effort",
                "approvalMode",
                "cwd",
            ],
        );
        self.approval(&mut req)?;
        let sandbox = if matches!(provider, "cursor" | "antigravity" | "grok") {
            "read-only"
        } else {
            "workspace-write"
        };
        let default = format!(
            "Cyberdeck orchestrator ({provider}{})",
            p["model"]
                .as_str()
                .map(|m| format!(":{m}"))
                .unwrap_or_default()
        );
        let description = if p["scope"] == "fleet" {
            "the full Cyberdeck fleet".to_owned()
        } else {
            format!("threads in {}", text(&p["cwd"]))
        };
        let can_create = creator.is_none_or(|b| {
            peer_grant_capabilities(array(&b["grant"]["capabilities"]))
                .iter()
                .any(|c| c == "orchestrator.create")
        });
        let prompt = text(&CONTRACT["prompt"][usize::from(can_create)]).replacen(
            "threads in _CWD_",
            &description,
            1,
        );
        merge(
            &mut req,
            json!({"sandbox":sandbox,"detached":true,"role":"orchestrator","kind":"orchestrator","orchestratorScope":p["scope"],"name":p["name"].as_str().unwrap_or(&default),"providerInstructions":prompt}),
        );
        Ok(req)
    }

    fn launch_bound(
        self: &Arc<Self>,
        p: &Value,
        peer: bool,
        depth: Option<u64>,
        instruction: Option<&str>,
        previous: Option<Value>,
    ) -> MethodResult {
        if peer {
            self.orc.validate_peer(p)?;
        }
        let creator = depth.map(|_| self.creator(p)).transpose()?;
        let req = self.prepare_orchestrator(p, creator.as_ref())?;
        let warnings = policy::warnings(&req, true);
        let activation = Arc::new(Mutex::new(None));
        let owner = activation.clone();
        let p_copy = p.clone();
        let prior = previous.clone();
        let live = self.clone();
        let actor = text(&p["actorSessionId"]);
        let receipt = instruction.map(str::to_owned);
        let native = matches!(
            text(&p["provider"]),
            "claude" | "codex" | "antigravity" | "grok"
        );
        let hook = Hook::new(self, actor, move |record| {
            let p = &p_copy;
            OrchestratorStore::with_binding_authority(&live.shared.ctx.state_dir,||{
                let creator=depth.map(|_|live.creator(p)).transpose()?;
                let id=text(&record["id"]);
                let key=orchestrator_key(text(&p["scope"]),text(&p["cwd"]));
                let key=if peer{peer_orchestrator_key(&key,id)}else{key};
                let scope=scope(p);
                let mut b=json!({"key":key,"kind":if peer{"peer"}else{"primary"},"sessionId":id,"provider":p["provider"],"cwd":p["cwd"],"sandbox":record["sandbox"],"scope":scope});
                copy(&mut b,p,&["model","effort"]);
                b["grant"]=launch_grant(id,&scope,creator.as_ref().map(|v|array(&v["grant"]["capabilities"])));
                b["createdAt"]=now().into();b["updatedAt"]=b["createdAt"].clone();
                if let Some(depth)=depth{
                    b["createdBy"]=json!({"sessionId":p["actorSessionId"],"approval":p["approval"],"depth":depth});
                    copy(&mut b["createdBy"],p,&["mutationId"]);
                }
                if let Some(token)=&receipt{b["initialInstructionId"]=token.clone().into();}
                {
                    let mut store=live.shared.bindings.lock();
                    if !peer&&store.get(&key).map_err(store_error)?!=prior{return Err(internal("ORCHESTRATOR_TARGET_STALE"))}
                    store.put(&b).map_err(store_error)?;
                }
                *owner.lock()=Some(b.clone());
                live.shared.invalidate(Cache::Catalog);
                live.feed.binding_changed(&b,false)?;
                crate::methods::leases::lifecycle::binding_session(live.shared.clone(),&b,Some(record))?;
                if let Some(token)=&receipt{
                    live.prepare_launch(text(&p["actorSessionId"]),record,text(&p["brief"]),token,native)?;
                }
                Ok(())
            }).map_err(store_error)?
        });
        let prompt = instruction
            .filter(|_| native)
            .map(|_| text(&p["brief"]).to_owned());
        let initial = instruction.filter(|_| native).map(str::to_owned);
        // Only a peer names its launching agent. The operator's own launches
        // keep the provider's folder question.
        let _vouch =
            depth.and_then(|_| self.core.vouch(text(&p["actorSessionId"]), text(&p["cwd"])));
        let launch = block(
            self.core
                .start(req, prompt, initial, None, Some(hook.clone())),
        );
        let binding = activation.lock().take();
        let session = match launch {
            Ok(r) => r,
            Err(e) => {
                let error = hook.failure.lock().take().unwrap_or_else(|| rpc(e));
                if let Some(b) = binding {
                    let key = text(&b["key"]);
                    let observed = crate::methods::leases::lifecycle::binding_session(
                        self.shared.clone(),
                        &b,
                        None,
                    );
                    OrchestratorStore::with_binding_authority(&self.shared.ctx.state_dir,||{
                        let mut store=self.shared.bindings.lock();
                        if store.get(key)?.is_some_and(|v|v["sessionId"]==b["sessionId"]){
                            if let Some(old)=previous{store.put(&old)?;}else{store.reset(key,&now())?;}
                            self.shared.invalidate(Cache::Catalog);
                        }
                        Ok::<_,StoreError>(())
                    }).map_err(store_error)?.map_err(|cleanup|RpcError::new("",format!("{error}; cleanup also failed to restore the orchestrator binding for {key}: {cleanup}")))?;
                    observed?;
                    if instruction.is_some() {
                        let _ = self.feed.flush_instructions(text(&b["sessionId"]));
                    }
                }
                return Err(error);
            }
        };
        let binding = binding
            .ok_or_else(|| internal("Orchestrator started without persisting its binding"))?;
        let mut result = json!({"binding":binding,"session":session,"created":true});
        if !warnings.is_empty() {
            result["warnings"] = json!(warnings)
        }
        Ok(result)
    }
}
use store::StoreError;
