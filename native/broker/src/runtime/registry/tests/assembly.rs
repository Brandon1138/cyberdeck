use super::*;
use crate::runtime::assembly::LaunchHooks;
use std::os::unix::fs::PermissionsExt;

struct Hooks(Mutex<Vec<&'static str>>);
impl LaunchHooks for Hooks {
    fn phase(&self, phase: &'static str) {
        self.0.lock().push(phase);
    }
    fn acquire(&self) -> Task<'_, Box<dyn Send>> {
        self.0.lock().push("acquire");
        Box::pin(async { Ok(Box::new(()) as Box<dyn Send>) })
    }
    fn before_spawn<'a>(&'a self, _: &'a SessionRecord) -> Task<'a> {
        self.0.lock().push("before");
        Box::pin(async { Ok(()) })
    }
    fn creation_failed(&self) {
        self.0.lock().push("failed")
    }
}
struct Factory(bool);
impl SessionRuntimeAdapter for Factory {
    fn create<'a>(&'a self, _: &'a ProviderLaunchSpec, replay: usize) -> Task<'a, RuntimeHandle> {
        Box::pin(async move {
            assert_eq!(replay, 1024 * 1024);
            if self.0 {
                Err(RegistryError::new("FAKE", "did not spawn"))
            } else {
                Ok(Arc::new(Fake::default()) as RuntimeHandle)
            }
        })
    }
}

#[tokio::test]
async fn scoped_launch_private_artifacts_failure_and_resume() {
    let (registry, old, _) = fixture();
    let mut assembly = SessionRuntimeAssembly::host(registry.clone());
    let mut record = record();
    record["profile"] = "scout".into();
    let hooks = Hooks(Default::default());
    let provider = AdapterFake::default();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let body = Bytes::from(crate::jsjson::to_vec(&json!({"config":"test"})).unwrap());
    for mode in [0o600, 0o700] {
        let plan = LaunchPlan {
            files: vec![LaunchFile {
                path: path.clone(),
                body: body.clone(),
                mode,
            }],
            ..Default::default()
        };
        let fail = mode == 0o700;
        assembly.factory = Arc::new(Factory(fail));
        let result = assembly
            .spawn_prepared_launch(&provider, &mut record, plan, &hooks)
            .await;
        assert_eq!(result.is_err(), fail);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), body);
        assert_eq!(
            tokio::fs::metadata(&path)
                .await
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            mode
        );
        let mut phases = vec!["prepare", "acquire", "before", "spawn"];
        if fail {
            phases.push("failed");
        }
        assert_eq!(*hooks.0.lock(), phases);
        hooks.0.lock().clear();
        assert_eq!(provider.cleanup.load(Ordering::SeqCst), fail);
    }
    let session = registry.session(ID).unwrap();
    let previous = registry.detach_for_resume(ID).unwrap();
    old.emit("API Error: 401");
    assert_eq!(registry.get(ID).unwrap()["executionState"], "active");
    let result = assembly
        .resume_session_runtime(
            &session,
            &provider,
            &mut record,
            LaunchPlan::default(),
            previous,
        )
        .await;
    assert!(matches!(result,Err(error) if error.message=="did not spawn"));
    assert!(registry.owns_process(ID).unwrap());
    old.emit(IDLE);
    assert!(!session.lock().readiness.pending());
    record["executor"] = "orbstack-container".into();
    let blocked = assembly
        .spawn_prepared_launch(&provider, &mut record, LaunchPlan::default(), &hooks)
        .await;
    assert!(matches!(blocked,Err(error) if error.code == "EXECUTOR_UNAVAILABLE"));
    assert_eq!(*hooks.0.lock(), ["prepare"]);
}

#[tokio::test]
async fn failed_scout_is_terminal_before_first_persist_and_linked_once() {
    let (reg, _, effects) = fixture();
    let assembly = SessionRuntimeAssembly::host(reg.clone());
    let mut child = record();
    child["id"] = "child".into();
    child["parentSessionId"] = ID.into();
    child["profile"] = "scout".into();
    child["scout"] = json!({"transport":"headless-stream-json","reportPath":"/fixture"});
    assembly
        .preserve_failed_scout_launch(
            child,
            "prepare",
            "test failure",
            Some(json!({"mode":"launch","args":["[redacted]"]})),
        )
        .await
        .unwrap();
    let session = reg.session("child").unwrap();
    assembly.register_session(&session).await.unwrap();
    let log = effects.log.lock();
    assert!(matches!(&log[0],Effect::Persist(v) if v["id"]=="child" &&
        v["executionState"]=="failed" && v["scout"]["terminalState"]=="failed" &&
        v["launchRecord"]["args"][0]=="[redacted]"));
    assert!(matches!(&log[1],Effect::Persist(v) if v["childIds"]==json!(["child"])));
    assert!(matches!(&log[2],Effect::Event(v) if v["type"]=="session.created"));
    assert!(matches!(&log[3],Effect::Transcript(v) if v["text"]=="session created"));
    assert_eq!(reg.get(ID).unwrap()["childIds"], json!(["child"]));
    assert!(!reg.owns_process("child").unwrap());
}

#[derive(Default)]
struct Turns {
    available: AtomicBool,
    committed: AtomicBool,
    inputs: Mutex<Vec<CaptureWorkerTurns>>,
}
impl TurnObservationPort for Turns {
    fn read_completion_ledger<'a>(&'a self, _: &'a str) -> Task<'a, Value> {
        Box::pin(async move {
            Ok(if self.committed.load(Ordering::SeqCst) {
                json!({"completedTurns":2,"canonicalTurns":1,
                    "turns":[{"data":{"turnNumber":1,"outcome":"cancelled"}},{"data":{"turnNumber":2}}]})
            } else {
                json!({"completedTurns":0,"canonicalTurns":0,"turns":[]})
            })
        })
    }
    fn observe_provider_turns(&self, input: CaptureWorkerTurns) -> Task<'_, WorkerTurnObservation> {
        Box::pin(async move {
            let mut observed = WorkerTurnObservation {
                session_id: input.session_id.clone(),
                provider: input.provider.clone(),
                turn_number: input.turn_number,
                native_source_available: Some(self.available.load(Ordering::SeqCst)),
                ..Default::default()
            };
            self.inputs.lock().push(input);
            for transport in ["terminal-replay-fallback", "provider-native"] {
                observed.turns.push(ObservedWorkerTurn {
                    transport: transport.into(),
                    ..Default::default()
                });
            }
            Ok(observed)
        })
    }
    fn commit_provider_turns(&self, observation: WorkerTurnObservation) -> Task<'_, Vec<Value>> {
        Box::pin(async move {
            assert_eq!(observation.turns.len(), 1);
            assert_eq!(observation.turns[0].transport, "provider-native");
            self.committed.store(true, Ordering::SeqCst);
            Ok(vec![json!({"data":{"turnNumber":1,"outcome":"cancelled"}})])
        })
    }
}

#[tokio::test]
async fn unavailable_recovery_fails_closed_and_negative_receipt_beats_aggregate() {
    let reg = LiveRegistry::new(Arc::new(Effects::default()), 128, 30);
    let mut stored = record();
    stored["initialInstructionId"] = "first".into();
    stored["codexActorMarker"] = true.into();
    let mut assembly = SessionRuntimeAssembly::host(reg.clone());
    let port = Arc::new(Turns::default());
    assembly.turns = Some(port.clone());
    let events = Arc::new(Mutex::new(Vec::new()));
    let out = events.clone();
    let _guard = reg.bus.subscribe(move |e| {
        if let SessionUpdate::InstructionState(e) = e {
            out.lock().push(e.clone())
        }
    });
    assembly.recover([stored.clone()]).await.unwrap();
    assert!(reg.session(ID).unwrap().lock().recovery_failure.is_some());
    let error = assembly
        .retry_initial_instruction_recovery(ID)
        .await
        .unwrap_err();
    assert_eq!(error.code, "SESSION_RESUME_UNAVAILABLE");
    assert!(!port.committed.load(Ordering::SeqCst));
    port.available.store(true, Ordering::SeqCst);
    assembly
        .retry_initial_instruction_recovery(ID)
        .await
        .unwrap();
    assert!(port.committed.load(Ordering::SeqCst));
    assert!(reg.session(ID).unwrap().lock().recovery_failure.is_none());
    assert_eq!(events.lock()[0].state, "cancelled");
    assert!(
        port.inputs
            .lock()
            .iter()
            .all(|i| i.codex_marker_required == Some(true)
                && i.allow_fallback == Some(false)
                && i.turn_number == 1)
    );
    reg.remove(ID);
    assembly.recover([stored]).await.unwrap();
    assert_eq!(port.inputs.lock().len(), 3);
    let session = reg.session(ID).unwrap();
    let r = session.lock();
    assert!(r.inputs.rendered.is_empty());
    assert_eq!((r.completed_turns, r.canonical_turns), (2, 1));
}
#[derive(Default)]
struct Delegated {
    held: Arc<AtomicBool>,
    fail: AtomicBool,
}
impl LaunchHooks for Delegated {
    fn acquire(&self) -> Task<'_, Box<dyn Send>> {
        let held = self.held.clone();
        Box::pin(async move {
            assert!(!held.swap(true, Ordering::SeqCst));
            let release = Subscription::new(move || held.store(false, Ordering::SeqCst));
            Ok(Box::new(release) as Box<dyn Send>)
        })
    }
    fn before_spawn<'a>(&'a self, record: &'a SessionRecord) -> Task<'a> {
        Box::pin(async move {
            assert!(self.held.load(Ordering::SeqCst));
            assert_eq!(record["execution"]["backendId"], "prepared");
            Ok(())
        })
    }
    fn creation_failed(&self) {
        panic!("backend error does not establish a direct factory failure");
    }
}
impl Executor for Delegated {
    fn start<'a>(
        &'a self,
        record: &'a mut SessionRecord,
        _: ProviderLaunchSpec,
        replay_bytes: usize,
        activate: Activation<'a>,
    ) -> Task<'a, RuntimeHandle> {
        Box::pin(async move {
            assert!(!self.held.load(Ordering::SeqCst));
            assert_eq!(record["executor"], "orbstack-container");
            assert_eq!(replay_bytes, 131072);
            record["execution"] = json!({"backendId":"prepared"});
            let result = activate
                .run(record, || async {
                    tokio::task::yield_now().await;
                    assert!(self.held.load(Ordering::SeqCst));
                    if self.fail.load(Ordering::SeqCst) {
                        return Err(RegistryError::new("BACKEND", "backend start failed"));
                    }
                    Ok(Arc::new(Fake::default()) as RuntimeHandle)
                })
                .await;
            assert!(!self.held.load(Ordering::SeqCst));
            result
        })
    }
}

#[tokio::test]
async fn delegated_activation_guards_only_backend_start_and_exposes_prepared_identity() {
    let (registry, _, _) = fixture();
    let mut assembly = SessionRuntimeAssembly::host(registry);
    let mut draft = record();
    draft["executor"] = "orbstack-container".into();
    let backend = Arc::new(Delegated::default());
    assembly.factory = Arc::new(Factory(true));
    assembly.executions = Some(backend.clone());
    for fail in [false, true] {
        let provider = AdapterFake::default();
        backend.fail.store(fail, Ordering::SeqCst);
        let result = assembly
            .spawn_prepared_launch(
                &provider,
                &mut draft,
                LaunchPlan::default(),
                backend.as_ref(),
            )
            .await;
        assert_eq!(draft["execution"]["backendId"], "prepared");
        assert_eq!(provider.cleanup.load(Ordering::SeqCst), fail);
        if fail {
            assert!(matches!(result,Err(error) if error.code == "BACKEND"));
        } else {
            assert_eq!(result.unwrap().pid(), 42);
        }
    }
}
