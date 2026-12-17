use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

type Backend = Arc<dyn WorkerExecutionPort>;
#[derive(Default)]
struct Admission {
    closed: bool,
    busy: IndexMap<String, Option<CancellationToken>>,
}
struct Permit<'a>(&'a ExecutionCoordinator, String);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.admission.lock().busy.shift_remove(&self.1);
        self.0.settled.notify_waiters();
    }
}
pub struct ExecutionCoordinator {
    pub store: Arc<ExecutionStore>,
    host: Backend,
    container: Option<Backend>,
    contexts: Option<Arc<dyn ContainerContexts>>,
    pub(super) reachable: AtomicBool,
    policy: Value,
    timeout_ms: i64,
    admission: Mutex<Admission>,
    settled: Notify,
    observers: Arc<Mutex<IndexMap<String, (Uuid, Subscription)>>>,
    exit_writers: Arc<tokio::sync::RwLock<()>>,
}
fn phase(row: &Value, name: &str) -> Value {
    let mut next = row.clone();
    next["phase"] = name.into();
    next["updatedAt"] = iso(now()).into();
    next
}
fn stopped(row: &Value, state: &Value) -> Value {
    let mut next = phase(row, "stopped");
    if state["guestExitCode"].is_i64() && state["oomKilled"].is_boolean() {
        next["guestOutcome"] =
            json!({"exitCode":state["guestExitCode"],"oomKilled":state["oomKilled"]});
    }
    next
}
impl ExecutionCoordinator {
    pub fn new(
        store: Arc<ExecutionStore>,
        host: Backend,
        container: Option<Backend>,
        contexts: Option<Arc<dyn ContainerContexts>>,
        policy: Value,
        timeout_ms: i64,
    ) -> Self {
        Self {
            store,
            host,
            reachable: AtomicBool::new(container.is_none()),
            container,
            contexts,
            policy,
            timeout_ms,
            admission: Default::default(),
            settled: Notify::new(),
            observers: Default::default(),
            exit_writers: Default::default(),
        }
    }
    fn claim(&self, id: &str, signal: Option<CancellationToken>) -> Result<Permit<'_>> {
        let mut a = self.admission.lock();
        if signal.is_some() && a.closed {
            return Err(err("EXECUTION_ADMISSION_CLOSED"));
        }
        if a.busy.contains_key(id) {
            return Err(err("EXECUTION_BUSY"));
        }
        a.busy.insert(id.into(), signal);
        Ok(Permit(self, id.into()))
    }
    pub async fn close_admission(&self) {
        {
            let mut a = self.admission.lock();
            a.closed = true;
            for signal in a.busy.values().flatten() {
                signal.cancel()
            }
        }
        loop {
            let done = self.settled.notified();
            if !self.admission.lock().busy.values().any(Option::is_some) {
                break;
            }
            done.await;
        }
    }
    fn backend(&self, executor: &Value) -> Option<Backend> {
        if executor == "host" {
            Some(self.host.clone())
        } else if executor == CONTAINER && self.reachable.load(Ordering::Acquire) {
            self.container.clone()
        } else {
            None
        }
    }
    async fn launch(
        &self,
        record: &mut Value,
        launch: ProviderLaunchSpec,
        replay: usize,
        activate: Activation<'_>,
        signal: CancellationToken,
    ) -> Result<RuntimeHandle> {
        let id = text(&record["id"]).to_owned();
        let request = resolve_worker_execution(record, &self.policy)?;
        let previous = self.store.get(&id);
        let backend = self.backend(&request["executor"]);
        if let Some(p) = previous.as_ref() {
            if p["request"] != request {
                return Err(err("EXECUTION_BINDING_CONFLICT"));
            }
            if let Some(b) = backend.as_ref() {
                let state = b.inspect(p["ref"].clone()).await.map_err(launch_error)?;
                if matches!(text(&state["state"]), "running" | "unreachable") {
                    return Err(err("EXECUTION_NOT_QUIESCENT"));
                }
                if p["phase"] == "destroyed" {
                    return Err(err("EXECUTION_RETIRED"));
                }
            }
        }
        let prior = previous.as_ref().map(|p| &p["ref"]);
        let mut r = json!({"brokerId":self.store.broker_id,"executionId":prior.map(|p|p["executionId"].clone()).unwrap_or_else(||json!(Uuid::new_v4())),
            "workerId":id,"sessionId":id,"generation":record["generation"].as_u64().unwrap_or(1),"executor":request["executor"],
            "workspaceId":prior.map(|p|&p["workspaceId"]).unwrap_or(&record["cwd"])});
        if let Some(b) = prior.and_then(|p| p.get("backendId")) {
            r["backendId"] = b.clone()
        }
        let mut intent = json!({"schemaVersion":1,"ref":r,"request":request,"phase":"preparing","updatedAt":iso(now())});
        self.store.put(&intent).await?;
        record["execution"] = r.clone();
        let result = async {
            let b = backend
                .as_ref()
                .ok_or_else(|| err("EXECUTOR_UNAVAILABLE"))?;
            check(&signal)?;
            let prepared = b
                .prepare(ExecutionLaunchInput {
                    record: record.clone(),
                    request: request.clone(),
                    identity: r.clone(),
                    launch,
                    signal: signal.clone(),
                })
                .await
                .map_err(launch_error)?;
            check(&signal)?;
            if [
                "executionId",
                "workerId",
                "sessionId",
                "brokerId",
                "generation",
                "executor",
            ]
            .iter()
            .any(|k| prepared.reference[*k] != r[*k])
            {
                return Err(err("EXECUTION_BINDING_CONFLICT"));
            }
            if request["executor"] == CONTAINER
                && let Some(ctx) = &self.contexts
            {
                let context = ctx
                    .get(&prepared.reference)
                    .await
                    .and_then(|ctx| ctx.ok_or_else(|| err("CONTAINER_CONTEXT_MISMATCH")))
                    .map_err(launch_error)?;
                contexts::apply_workspace(record, &context);
            }
            intent = phase(&intent, "ready");
            intent["ref"] = prepared.reference.clone();
            self.store.put(&intent).await?;
            record["execution"] = intent["ref"].clone();
            let runtime = activate
                .run(record, || async {
                    check(&signal)?;
                    b.start(prepared, replay).await.map_err(launch_error)
                })
                .await?;
            // Activation and its authority are out of scope before the running fsync.
            check(&signal)?;
            let mut running = phase(&intent, "running");
            if request["executor"] == CONTAINER {
                running["attemptDeadline"] = iso(now() + self.timeout_ms).into()
            }
            self.store.put(&running).await?;
            check(&signal)?;
            self.observe(id.clone(), intent["ref"].clone(), b.clone(), &runtime);
            Ok(runtime)
        }
        .await;
        if let Err(e) = result {
            let failed = if let Some(b) = backend {
                !b.stop(intent["ref"].clone(), true)
                    .await
                    .is_ok_and(|s| matches!(text(&s["state"]), "stopped" | "absent"))
            } else {
                false
            };
            let mut failure = phase(&intent, "failed");
            failure["failure"] = if intent["phase"] == "preparing" {
                "prepare"
            } else {
                "start"
            }
            .into();
            failure["cleanupEligibleAt"] = iso(now() + 86_400_000).into();
            failure["cleanupFailed"] = failed.into();
            let _ = self.store.put(&failure).await;
            if e.code == "EXECUTION_QUEUE_CANCELLED" && self.admission.lock().closed {
                return Err(err("EXECUTION_ADMISSION_CLOSED"));
            }
            return Err(e);
        }
        result
    }
    /// After SessionCore stops every process, no new callback may start a
    /// journal append. Await any admitted inspection, append and activity.
    pub(super) async fn drain_exits(&self) {
        let retired = std::mem::take(&mut *self.observers.lock());
        drop(retired);
        drop(self.exit_writers.write().await);
    }
    fn observe(&self, id: String, r: Value, b: Backend, h: &RuntimeHandle) {
        let key = id.clone();
        let token = Uuid::new_v4();
        // Do not retain a backend through its own runtime listener. During
        // shutdown, removing the observer could otherwise drop the last
        // backend and recursively unsubscribe while the stream is locked.
        let backend = Arc::downgrade(&b);
        let weak = Arc::downgrade(&self.observers);
        let exits = self.exit_writers.clone();
        let store = self.store.clone();
        let mut observers = self.observers.lock();
        let (_, sub) = h.subscribe(Arc::new(move |event| {
            if !matches!(event, RuntimeEvent::Exit(_)) {
                return;
            }
            let Some(map) = weak.upgrade() else { return };
            let Ok(ticket) = exits.clone().try_read_owned() else {
                return;
            };
            {
                let mut m = map.lock();
                if m.get(&key).is_none_or(|(t, _)| *t != token) {
                    return;
                }
                m.shift_remove(&key);
            }
            let Some(b) = backend.upgrade() else { return };
            b.runtime_exited(&r);
            let (store, r, id) = (store.clone(), r.clone(), key.clone());
            tokio::spawn(async move {
                let _ticket = ticket;
                if let Ok(state) = b.inspect(r.clone()).await
                    && state["state"] == "stopped"
                    && let Some(current) = store.get(&id)
                    && current["phase"] == "running"
                    && current["ref"] == r
                {
                    let _ = store
                        .replace(&stopped(&current, &state), Some(current))
                        .await;
                }
            });
        }));
        observers.insert(id, (token, sub));
    }
    pub async fn renew_attempt(&self, id: &str, expires: &str) -> Result<&'static str> {
        let Ok(_permit) = self.claim(id, None) else {
            return Ok("not-running");
        };
        let Some(row) = self.store.get(id) else {
            return Ok("not-running");
        };
        let before = jsjson::date_parse_ms(text(&row["renewedLeaseExpiresAt"])).unwrap_or(0);
        if row["phase"] != "running"
            || row["ref"]["executor"] != CONTAINER
            || jsjson::date_parse_ms(expires).is_none_or(|n| n <= before)
        {
            return Ok("not-running");
        }
        let mut next = phase(&row, "running");
        next["renewedLeaseExpiresAt"] = expires.into();
        next["attemptDeadline"] = iso(now() + self.timeout_ms).into();
        self.store.replace(&next, Some(row)).await?;
        Ok("renewed")
    }
    fn still_stopping(&self, candidate: &Value) -> bool {
        self.store
            .get(text(&candidate["ref"]["sessionId"]))
            .is_some_and(|r| r["phase"] == "stopping" && journal::same_attempt(&r, candidate))
    }
    pub async fn expire_attempts(&self, when: Option<i64>) -> Result<()> {
        for candidate in self.store.due(Sweep::Timeout, when) {
            let id = text(&candidate["ref"]["sessionId"]);
            let Ok(_permit) = self.claim(id, None) else {
                self.store.defer(&candidate);
                continue;
            };
            if !self.store.still_due(Sweep::Timeout, &candidate, when) {
                continue;
            }
            let mut stopping = phase(&candidate, "stopping");
            stopping["failure"] = "timeout".into();
            let result = async {
                self.store
                    .replace(&stopping, Some(candidate.clone()))
                    .await?;
                if !self.still_stopping(&candidate) {
                    return Ok(());
                }
                let backend = self
                    .backend(&candidate["ref"]["executor"])
                    .ok_or_else(|| err("EXECUTOR_UNAVAILABLE"))?;
                let state = backend.stop(candidate["ref"].clone(), false).await?;
                if state["state"] != "stopped" {
                    return Err(err("EXECUTION_NOT_QUIESCENT"));
                }
                let mut next = stopped(&stopping, &state);
                next["cleanupFailed"] = false.into();
                self.store.put(&next).await
            }
            .await;
            if result.is_err()
                && self
                    .store
                    .get(id)
                    .is_some_and(|p| Arc::ptr_eq(&p, &candidate) || self.still_stopping(&candidate))
            {
                let mut next = phase(&stopping, "failed");
                next["cleanupFailed"] = true.into();
                let saved = self.store.put(&next).await;
                self.store.defer(&candidate);
                saved?;
            }
        }
        Ok(())
    }
    async fn retire_owned(&self, id: &str) -> Result<()> {
        let _permit = self.claim(id, None)?;
        let Some(prior) = self.store.get(id) else {
            return Ok(());
        };
        if prior["ref"]["executor"] == "host" || prior["phase"] == "destroyed" {
            return Ok(());
        }
        let mut current = (*prior).clone();
        let mut conflict = false;
        let result = async {
            let b = self
                .backend(&current["ref"]["executor"])
                .ok_or_else(|| err("EXECUTOR_UNAVAILABLE"))?;
            current = phase(&current, "stopping");
            self.store.put(&current).await?;
            if !self.still_stopping(&current) {
                conflict = true;
                return Err(err("EXECUTION_BINDING_CONFLICT"));
            }
            let state = b.stop(current["ref"].clone(), false).await?;
            if !matches!(text(&state["state"]), "stopped" | "absent") {
                return Err(err("EXECUTION_NOT_QUIESCENT"));
            }
            if current.get("manifestRef").is_none() {
                current = phase(&current, "collecting");
                self.store.put(&current).await?;
                let c = b.collect(current["ref"].clone()).await?;
                if !c.complete || c.manifest_ref.is_empty() {
                    return Err(err("EXECUTION_COLLECTION_INCOMPLETE"));
                }
                current["manifestRef"] = c.manifest_ref.into();
            }
            current = phase(&current, "retained");
            self.store.put(&current).await?;
            b.destroy(current["ref"].clone()).await?;
            let mut done = phase(&current, "destroyed");
            done["cleanupFailed"] = false.into();
            self.store.put(&done).await
        }
        .await;
        if result.is_err() && !conflict {
            current = phase(&current, "failed");
            current["cleanupFailed"] = true.into();
            current["failure"] = "recovery".into();
            let _ = self.store.put(&current).await;
        }
        result
    }
    /// Only run against the startup set while guest admission is closed.
    pub(super) async fn reconcile(&self) -> Result<Value> {
        let mut report = json!({"stopped":[],"unreachable":[],"absent":[]});
        for row in self.store.list() {
            let r = &row["ref"];
            if r["executor"] == "host" || row["phase"] == "destroyed" {
                continue;
            }
            let mut state = Value::Null;
            if let Some(b) = &self.container {
                state = b.inspect(r.clone()).await?;
                if state["state"] == "running" {
                    self.store.put(&phase(&row, "stopping")).await?;
                    state = b.stop(r.clone(), false).await.unwrap_or_default();
                }
            }
            let key = match text(&state["state"]) {
                "absent" => {
                    let mut next = phase(&row, "failed");
                    next["failure"] = "recovery".into();
                    self.store.put(&next).await?;
                    "absent"
                }
                "stopped" => {
                    self.store.put(&phase(&row, "stopped")).await?;
                    "stopped"
                }
                _ => "unreachable",
            };
            report[key]
                .as_array_mut()
                .expect("report list")
                .push(r["executionId"].clone());
        }
        Ok(report)
    }
}
impl Executor for ExecutionCoordinator {
    fn start<'a>(
        &'a self,
        record: &'a mut Value,
        launch: ProviderLaunchSpec,
        replay: usize,
        activate: Activation<'a>,
    ) -> Task<'a, RuntimeHandle> {
        Box::pin(async move {
            let signal = CancellationToken::new();
            let _permit = self.claim(text(&record["id"]), Some(signal.clone()))?;
            self.launch(record, launch, replay, activate, signal).await
        })
    }
    fn cancel_start(&self, id: &str) -> bool {
        if let Some(Some(s)) = self.admission.lock().busy.get(id) {
            s.cancel();
            true
        } else {
            false
        }
    }
    fn retire<'a>(&'a self, id: &'a str) -> Task<'a> {
        Box::pin(self.retire_owned(id))
    }
}
