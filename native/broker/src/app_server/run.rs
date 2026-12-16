use super::{
    job::{Job, failed},
    *,
};
use tokio::time::{Duration, Instant, sleep_until};

async fn wait(deadline: Option<Instant>) {
    match deadline {
        Some(d) => sleep_until(d).await,
        None => std::future::pending().await,
    }
}
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> store::Result<T> + Send + 'static,
) -> Result<T> {
    crate::server::writers::spawn(work)
        .await
        .map_err(Error::process)?
        .map_err(|e| Error::new(e.code(), e.to_string()))
}
struct Lease {
    manager: Arc<dyn LeasePort>,
    grant: Value,
    ttl: u64,
    next: Instant,
}
impl Lease {
    fn period(ttl: u64) -> Duration {
        Duration::from_millis((ttl / 2).max(1))
    }
    async fn acquire(options: &Options, input: &Value) -> Result<Option<Self>> {
        let Some(manager) = options
            .lease_manager
            .clone()
            .filter(|_| input["request"]["sandbox"] == "workspace-write")
        else {
            return Ok(None);
        };
        let cwd = &input["request"]["cwd"];
        let mut params = json!({"repositoryPath":cwd,"worktreePath":cwd,"access":"workspace-write","holderJobId":input["jobId"]});
        if let Some(ttl) = options.lease_ttl_ms {
            params["ttlMs"] = ttl.into()
        }
        let port = manager.clone();
        let grant = blocking(move || port.acquire(&params)).await?;
        let ttl = options.lease_ttl_ms.unwrap_or(30000);
        Ok(Some(Self {
            manager,
            grant,
            ttl,
            next: Instant::now() + Self::period(ttl),
        }))
    }
    async fn renew(&mut self) -> Result<()> {
        let manager = self.manager.clone();
        let grant = self.grant.clone();
        let ttl = self.ttl;
        self.grant = blocking(move || manager.renew(&grant, ttl))
            .await
            .map_err(|e| {
                Error::new(
                    "LEASE_HEARTBEAT",
                    format!("App Server write lease heartbeat failed: {e}"),
                )
            })?;
        self.next = Instant::now() + Self::period(ttl);
        Ok(())
    }
    async fn release(self) -> Result<()> {
        blocking(move || self.manager.release(&self.grant)).await
    }
}
impl Inner {
    fn spawn(&self, request: &Value) -> Result<Box<dyn AppServerProcessHandle>> {
        let ambient;
        let env = if let Some(source) = &self.options.source_environment {
            source
        } else {
            ambient = std::env::vars_os()
                .filter_map(|(k, v)| {
                    Some((
                        k.into_string().ok()?,
                        jsjson::from_utf16(v.to_string_lossy().encode_utf16()),
                    ))
                })
                .collect();
            &ambient
        };
        let command = build_app_server_command(request, env, self.options.policy.as_ref());
        self.options.spawn.spawn(command)
    }
    pub(super) async fn run(
        self: Arc<Self>,
        request: Value,
        accepted: oneshot::Sender<Result<Value>>,
        mut rx: watch::Receiver<Option<Option<String>>>,
    ) {
        let id = request["jobId"].as_str().expect("validated job id");
        let mut lease = match Lease::acquire(&self.options, &request).await {
            Ok(grant) => grant,
            Err(e) => {
                self.registry.lock().running.remove(id);
                let _ = accepted.send(Err(e));
                return;
            }
        };
        let inner = self.clone();
        let launch = request.clone();
        let pending = rx.clone();
        let spawn = tokio::task::spawn_blocking(move || {
            if pending.borrow().is_some() {
                return Err(Error::plain("Job cancelled before spawn"));
            }
            inner.spawn(&launch)
        })
        .await
        .map_err(Error::process)
        .and_then(|v| v);
        let mut process = match spawn {
            Ok(p) => p,
            Err(e) => {
                self.registry.lock().running.remove(id);
                let mut error = e;
                if let Some(lease) = lease
                    && let Err(e) = lease.release().await
                {
                    error = e
                }
                let _ = accepted.send(Err(error));
                return;
            }
        };
        let mut job = Job::new(&self, &request, accepted);
        let outcome = supervise(&mut job, process.as_mut(), &mut rx, &mut lease).await;
        // Cancellation and terminal selection linearize under the same lock.
        // Cleanup may take arbitrarily longer than the provider's final frame.
        let cancelled = self
            .registry
            .lock()
            .running
            .remove(id)
            .and_then(|tx| tx.borrow().clone());
        let outcome = if cancelled.is_some() {
            job.cancelled = cancelled;
            Ok(job.cancellation())
        } else {
            outcome
        };
        process.close().await;
        let release = if let Some(lease) = lease {
            lease.release().await
        } else {
            Ok(())
        };
        if let Some(tx) = job.accepted.take() {
            let error = release
                .err()
                .or_else(|| outcome.err())
                .unwrap_or_else(|| Error::plain("App Server job reached terminal state"));
            let _ = tx.send(Err(error));
            return;
        }
        let mut result = match release {
            Err(e) => job.fatal(Error::new(
                "DISCONNECTED",
                format!("App Server write lease release failed: {e}"),
            )),
            Ok(()) => outcome.unwrap_or_else(|e| job.fatal(e)),
        };
        if let Some(store) = self.options.artifact_store.clone()
            && result["outcome"] == "completed"
            && let Some(text) = result["summary"].as_str()
        {
            let text = text.to_owned();
            let metadata = json!({"name":"codex-result.txt","logicalKind":"provider-result","mediaType":"text/plain","producedByJobId":id});
            match blocking(move || store.write(&text, &metadata)).await {
                Ok(descriptor) => result["artifacts"] = Value::Array(vec![descriptor]),
                Err(e) => {
                    result = failed(
                        "DISPATCH_REJECTED",
                        format!(
                            "Codex result artifact persistence failed: {e}; correlationId={}",
                            protocol::string(request.get("correlationId"))
                        ),
                    )
                }
            }
        }
        let mut report = json!({"schemaVersion":1,"jobId":id,"correlationId":request["correlationId"],"reportedAt":self.options.sources.now(),"result":result});
        if let Some(usage) = job.usage {
            report["usage"] = usage
        }
        // Use the same ordered JobReport schema the receiving control plane validates.
        // On an invalid injected descriptor, surface a failure instead of publishing it.
        let mut envelope = json!({});
        envelope["report"] = report;
        match jobs::schema::params("job.report", &envelope) {
            Ok(parsed) => self.reports.emit(&parsed["report"]),
            Err(issues) => {
                let mut report = envelope["report"].take();
                report["result"] = failed(
                    "DISPATCH_REJECTED",
                    format!(
                        "Invalid App Server report: {}",
                        jsjson::stringify(&Value::Array(issues)).unwrap_or_default()
                    ),
                );
                self.reports.emit(&report);
            }
        }
    }
}

async fn supervise(
    job: &mut Job<'_>,
    process: &mut (dyn AppServerProcessHandle + 'static),
    cancel: &mut watch::Receiver<Option<Option<String>>>,
    lease: &mut Option<Lease>,
) -> Result<Value> {
    job.initialize(process)?;
    loop {
        tokio::select! {
            biased;
            _=wait(job.cancellation_deadline)=>return Ok(job.cancellation()),
            _=cancel.changed()=>{
                job.cancelled=cancel.borrow_and_update().clone();
                if job.accepted.is_some() {
                    return Ok(job.cancellation());
                }
                job.deadline=None;
                job.interrupt(process);
                job.cancellation_deadline.get_or_insert_with(||Instant::now()+Duration::from_secs(1));
            },
            _=wait(job.request_deadline())=>return Err(job.request_timeout()),
            _=wait(job.deadline)=>{
                job.interrupt(process);
                return Ok(json!({"outcome":"timedOut"}))
            },
            _=wait(lease.as_ref().map(|l|l.next))=>{
                if let Some(lease)=lease{lease.renew().await?}
            },
            event=process.next()=>{
                for frame in job.event(event)?{
                    if let Some(result)=job.frame(process,&frame).await?{return Ok(result)}
                }
            }
        }
    }
}
