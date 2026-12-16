use super::*;
struct Running {
    generation: u64,
    handle: RuntimeHandle,
    _exit: Subscription,
}
type Processes = Arc<Mutex<IndexMap<String, Running>>>;
struct Starting<'a>(&'a Mutex<indexmap::IndexSet<String>>, String);
impl Drop for Starting<'_> {
    fn drop(&mut self) {
        self.0.lock().shift_remove(&self.1);
    }
}
pub struct HostExecutor {
    factory: Arc<dyn SessionRuntimeAdapter>,
    running: Processes,
    spawning: Mutex<indexmap::IndexSet<String>>,
}
impl HostExecutor {
    pub fn new(factory: Arc<dyn SessionRuntimeAdapter>) -> Self {
        Self {
            factory,
            running: Default::default(),
            spawning: Default::default(),
        }
    }
    fn get(&self, r: &Value) -> Option<RuntimeHandle> {
        self.running
            .lock()
            .get(text(&r["executionId"]))
            .filter(|v| v.generation == r["generation"].as_u64().unwrap_or(1))
            .map(|v| v.handle.clone())
    }
}
impl WorkerExecutionPort for HostExecutor {
    fn runtime_exited(&self, reference: &Value) {
        let id = text(&reference["executionId"]);
        let mut running = self.running.lock();
        if running
            .get(id)
            .is_some_and(|p| p.generation == reference["generation"].as_u64().unwrap_or(1))
        {
            running.shift_remove(id);
        }
    }
    fn prepare(&self, input: ExecutionLaunchInput) -> Task<'_, PreparedExecution> {
        Box::pin(async move {
            if input.request["executor"] != "host" {
                return Err(err("EXECUTOR_MISMATCH"));
            }
            let mut r = input.identity;
            r["executor"] = "host".into();
            r["workspaceId"] = input.record["cwd"].clone();
            Ok(PreparedExecution {
                reference: r,
                launch: input.launch,
            })
        })
    }
    fn start(&self, prepared: PreparedExecution, replay: usize) -> Task<'_, RuntimeHandle> {
        Box::pin(async move {
            if prepared.reference["executor"] != "host" {
                return Err(err("EXECUTOR_MISMATCH"));
            }
            let id = text(&prepared.reference["executionId"]).to_owned();
            // Only serialize attempts for the same execution. Dropping a
            // pending factory future must also relinquish its reservation.
            if !self.spawning.lock().insert(id.clone()) {
                return Err(err("EXECUTION_ALREADY_RUNNING"));
            }
            let _guard = Starting(&self.spawning, id.clone());
            if self.running.lock().contains_key(&id) {
                return Err(err("EXECUTION_ALREADY_RUNNING"));
            }
            let handle = self.factory.create(&prepared.launch, replay).await?;
            let weak = Arc::downgrade(&self.running);
            let key = id.clone();
            let generation = prepared.reference["generation"].as_u64().unwrap_or(1);
            let owner = Arc::downgrade(&handle);
            let mut running = self.running.lock();
            let (_, exit) = handle.subscribe(Arc::new(move |event| {
                if matches!(event, RuntimeEvent::Exit(_))
                    && let Some(running) = weak.upgrade()
                {
                    let mut map = running.lock();
                    if map.get(&key).is_some_and(|v| {
                        v.generation == generation && owner.ptr_eq(&Arc::downgrade(&v.handle))
                    }) {
                        map.shift_remove(&key);
                    }
                }
            }));
            running.insert(
                id,
                Running {
                    generation,
                    handle: handle.clone(),
                    _exit: exit,
                },
            );
            Ok(handle)
        })
    }
    fn inspect(&self, r: Value) -> Task<'_, Value> {
        Box::pin(async move {
            Ok(json!({"ref":r,"state":if self.get(&r).is_some(){"running"}else{"stopped"}}))
        })
    }
    fn stop(&self, r: Value, force: bool) -> Task<'_, Value> {
        Box::pin(async move {
            use nix::sys::signal::Signal;
            if let Some(h) = self.get(&r) {
                h.kill(Some(if force {
                    Signal::SIGKILL
                } else {
                    Signal::SIGTERM
                }))?
            }
            self.inspect(r).await
        })
    }
    fn collect(&self, _: Value) -> Task<'_, CollectedExecution> {
        Box::pin(async {
            Ok(CollectedExecution {
                manifest_ref: String::new(),
                complete: false,
            })
        })
    }
    fn destroy(&self, r: Value) -> Task<'_> {
        Box::pin(async move {
            if self.get(&r).is_some() {
                return Err(err("EXECUTION_STILL_RUNNING"));
            }
            Ok(())
        })
    }
}
