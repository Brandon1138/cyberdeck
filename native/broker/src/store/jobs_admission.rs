//! Internal admission and adapter boundary. Phase 3 owns submit/delegate/cancel RPCs.
use super::*;

pub(crate) struct Dispatch {
    pub id: String,
    adapter: Arc<dyn Adapter>,
    request: Value,
}
impl Dispatch {
    pub fn begin(&self) -> Handshake {
        self.adapter.begin(&self.request)
    }
    pub fn writes_state(&self) -> bool {
        self.request["request"]["provider"] == "codex"
    }
}

impl JobControlPlane {
    pub(crate) fn defer_dispatch(&mut self) {
        self.deferred = true;
    }
    pub(crate) fn has_adapters(&self) -> bool {
        !self.adapters.is_empty()
    }
    pub fn register_adapter(&mut self, provider: &str, adapter: Box<dyn Adapter>) {
        self.adapters.insert(provider.into(), adapter.into());
    }
    pub fn submit(&mut self, input: &Value) -> Result<Value> {
        self.create(schema::params("job.submit", input).map_err(invalid)?, false)
    }
    pub fn delegate(&mut self, input: &Value) -> Result<Value> {
        self.create(
            schema::params("job.delegate", input).map_err(invalid)?,
            true,
        )
    }
    fn create(&mut self, params: Value, delegate: bool) -> Result<Value> {
        let parent = params["parentJobId"].as_str();
        if let Some(id) = parent {
            if !self.jobs.contains_key(id) {
                return Err(error("JOB_NOT_FOUND", format!("Unknown parent job {id}")));
            }
            let depth = self.scope(id).1;
            if depth >= self.max_depth {
                return Err(error(
                    "MAX_DELEGATION_DEPTH",
                    format!(
                        "Delegation depth {} exceeds the configured maximum of {}",
                        depth + 1,
                        self.max_depth
                    ),
                ));
            }
        }
        let key = string(
            &params,
            if delegate {
                "delegationId"
            } else {
                "idempotencyKey"
            },
        )?;
        let correlation = params["correlationId"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| self.sources.id());
        if let Some(id) = self.keys.get(key) {
            return Ok(json!({"job":self.jobs[id]["record"],"deduplicated":true}));
        }
        let mut request = params["request"].clone();
        if let Some(parent) = parent
            && request.get("workerMode").is_none()
        {
            copy_fields(
                &mut request,
                &self.jobs[parent]["record"]["request"],
                &["workerMode"],
            )
        }
        let provider = string(&request, "provider")?;
        if !matches!(provider, "claude" | "codex") && !self.adapters.contains_key(provider) {
            return Err(error(
                "PROVIDER_NOT_REGISTERED",
                format!("Provider {provider} is not registered"),
            ));
        }
        let model = request["model"].as_str();
        if (parent.is_some() || params.get("parentSessionId").is_some())
            && model.is_some_and(|s| s.split('-').any(|p| p.eq_ignore_ascii_case("fable")))
        {
            return Err(error(
                "FABLE_REQUIRES_EXPLICIT_HUMAN_START",
                "A delegated job may not request a Fable model; Fable requires an explicit human start",
            ));
        }
        if provider == "claude" && model.is_none() {
            return Err(error(
                "CLAUDE_LAUNCH_REQUIRES_EXPLICIT_MODEL",
                "A live Claude launch requires an explicit operator-selected model",
            ));
        }
        let id = self.sources.id();
        let root = parent
            .map(|p| self.scope(p).0)
            .unwrap_or_else(|| id.clone());
        self.budgets.admit(&root, &id).map_err(|why| {
            error(
                "BUDGET_EXCEEDED",
                format!("Budget scope {root} refused another job: {why}"),
            )
        })?;
        let now = self.sources.now();
        let mut record = json!({"schemaVersion":1,"id":id,"correlationId":correlation,"request":request,"lifecycle":{"status":"queued","enqueuedAt":now},"createdAt":now,"updatedAt":now});
        copy_fields(&mut record, &params, &["parentJobId", "sessionId"]);
        let mut entry = json!({"record":record,"idempotencyKey":key});
        copy_fields(&mut entry, &params, &["parentSessionId"]);
        self.keys.insert(key.into(), id.clone());
        self.persist(&id, entry)?;
        self.emit("job.submitted",json!({"jobId":id,"provider":provider,"correlationId":correlation,"parentJobId":parent}))?;
        if delegate {
            self.emit("delegation.created",json!({"delegationId":key,"jobId":id,"correlationId":correlation,"parentJobId":parent,"parentSessionId":params["parentSessionId"]}))?;
        }
        let mut candidate =
            json!({"jobId":id,"provider":provider,"repositoryKey":request["cwd"],"enqueuedAt":now});
        copy_fields(&mut candidate, &request, &["model"]);
        self.scheduler.enqueue(candidate);
        self.pump()?;
        Ok(json!({"job":self.jobs[&id]["record"],"deduplicated":false}))
    }
    pub fn pump(&mut self) -> Result<()> {
        // Standalone store users supply synchronous adapters. Writable RPCs
        // drive the same reservation and publication steps asynchronously.
        if !self.deferred {
            while let Some(dispatch) = self.reserve()? {
                let outcome = dispatch.adapter.dispatch(&dispatch.request);
                self.finish_dispatch(&dispatch.id, outcome)?;
            }
        }
        Ok(())
    }

    pub(crate) fn reserve(&mut self) -> Result<Option<Dispatch>> {
        if self.dispatching.is_some() {
            return Ok(None);
        }
        while let Some(reservation) = self.scheduler.admit_next() {
            let id = string(&reservation, "jobId")?;
            let Some(entry) = self
                .jobs
                .get(id)
                .filter(|e| e["record"]["lifecycle"]["status"] == "queued")
            else {
                self.scheduler.release(id);
                continue;
            };
            let provider = string(&reservation, "provider")?;
            let Some(adapter) = self.adapters.get(provider).cloned() else {
                self.reject(id, format!("No adapter registered for provider {provider}"))?;
                continue;
            };
            let record = &entry["record"];
            let request = json!({"schemaVersion":1, "jobId":id, "correlationId":record["correlationId"],
                "request":record["request"]});
            self.dispatching = Some(id.to_owned());
            return Ok(Some(Dispatch {
                id: id.into(),
                adapter,
                request,
            }));
        }
        Ok(None)
    }

    fn reject(&mut self, id: &str, message: String) -> Result<()> {
        self.settle(id,&json!({"outcome":"failed","error":{"code":"DISPATCH_REJECTED","message":message},"artifacts":[]}),None)
    }

    pub(crate) fn finish_dispatch(
        &mut self,
        id: &str,
        outcome: std::result::Result<(), String>,
    ) -> Result<()> {
        if self.dispatching.as_deref() != Some(id) {
            return Err(StoreError::Invalid("Unexpected job dispatch reservation"));
        }
        self.dispatching = None;
        let cancel = std::mem::take(&mut self.cancel_on_accept);
        let entry = &self.jobs[id];
        let record = &entry["record"];
        let provider = string(&record["request"], "provider")?.to_owned();
        if record["lifecycle"]["status"] != "queued" {
            // Cancellation won before the provider installed its handle.
            if outcome.is_ok() && cancel {
                let mut request =
                    json!({"schemaVersion":1,"jobId":id,"correlationId":record["correlationId"]});
                copy_fields(&mut request, &record["lifecycle"]["result"], &["reason"]);
                self.adapters[&provider].cancel(&request)?;
            }
            return Ok(());
        }
        if let Err(message) = outcome {
            return self.reject(id, message);
        }
        let mut next = entry.clone();
        let now = self.sources.now();
        next["record"]["lifecycle"] = json!({"status":"dispatched","dispatchedAt":now});
        next["record"]["updatedAt"] = now.into();
        self.persist(id, next)?;
        self.emit("job.dispatched", json!({"jobId":id,"provider":provider}))
    }

    pub fn cancel(&mut self, id: &str, reason: Option<&str>) -> Result<Value> {
        let entry = self
            .jobs
            .get(id)
            .ok_or_else(|| error("JOB_NOT_FOUND", format!("Unknown job {id}")))?;
        let record = &entry["record"];
        let status = string(&record["lifecycle"], "status")?;
        if status == "settled" {
            return Err(error(
                "JOB_ALREADY_TERMINAL",
                format!("Job {id} is already terminal"),
            ));
        }
        let mut result = json!({"outcome":"cancelled"});
        if let Some(reason) = reason {
            result["reason"] = reason.into()
        }
        let mut reply = json!({"accepted":true,"jobId":id});
        let starting = self.dispatching.as_deref() == Some(id);
        if (starting || !matches!(status, "queued" | "interrupted"))
            && let Some(adapter) = self.adapters.get(string(&record["request"], "provider")?)
        {
            let mut request =
                json!({"schemaVersion":1,"jobId":id,"correlationId":record["correlationId"]});
            copy_fields(&mut request, &result, &["reason"]);
            let provider = schema::cancellation(&adapter.cancel(&request)?)?;
            if starting && provider["code"] == "JOB_NOT_FOUND" {
                self.cancel_on_accept = true;
            } else {
                reply = provider;
            }
        }
        if reply["accepted"] == true {
            self.settle(id, &result, None)?;
            self.pump()?;
        }
        Ok(reply)
    }
    pub fn shutdown(&mut self, reason: &str) {
        self.scheduler.set_open(false);
        for id in self.jobs.keys().cloned().collect::<Vec<_>>() {
            if self.jobs[&id]["record"]["lifecycle"]["status"] != "settled" {
                let _ = self.cancel(&id, Some(&format!("Broker shutdown ({reason})")));
            }
        }
    }
}

fn invalid(issues: Vec<Value>) -> StoreError {
    error(
        "INVALID_REQUEST",
        jsjson::pretty(&issues).unwrap_or_default(),
    )
}
