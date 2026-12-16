use super::*;
use crate::{
    paths::AppPaths,
    protocol::{JsonlDecoder, ServerFrame},
    server::{Connection, MethodRegistry},
};
#[derive(Default)]
struct Audit {
    held: Arc<AtomicBool>,
    events: Mutex<Vec<String>>,
    reject: AtomicBool,
}
struct Guard(Arc<AtomicBool>);
impl Drop for Guard {
    fn drop(&mut self) {
        assert!(self.0.swap(false, Ordering::SeqCst))
    }
}
impl LaunchHooks for Audit {
    fn acquire(&self) -> Task<'_, Box<dyn Send>> {
        Box::pin(async {
            assert!(!self.held.swap(true, Ordering::SeqCst));
            Ok(Box::new(Guard(self.held.clone())) as Box<dyn Send>)
        })
    }
    fn before_spawn<'a>(&'a self, r: &'a Value) -> Task<'a> {
        Box::pin(async move {
            assert!(self.held.load(Ordering::Acquire));
            assert_eq!(self.events.lock().last().unwrap(), "ready");
            assert_eq!(r["execution"]["workspaceId"], r["cwd"]);
            assert_eq!(r["execution"]["generation"], r["generation"]);
            if self.reject.load(Ordering::Acquire) {
                return Err(err("ADMISSION_DENIED"));
            }
            Ok(())
        })
    }
}
impl SessionRuntimeAdapter for Audit {
    fn create<'a>(&'a self, _: &'a ProviderLaunchSpec, _: usize) -> Task<'a, RuntimeHandle> {
        Box::pin(async {
            assert!(self.held.load(Ordering::Acquire));
            Ok(Arc::new(Process::default()) as RuntimeHandle)
        })
    }
}
impl ActivitySink for Audit {
    fn append(&self, e: Value) -> Task<'_> {
        Box::pin(async move {
            assert!(!self.held.load(Ordering::Acquire));
            assert_eq!(e["kind"], "execution.lifecycle");
            self.events.lock().push(text(&e["executionPhase"]).into());
            Ok(())
        })
    }
}
fn assembly(exec: Arc<ExecutionCoordinator>) -> SessionRuntimeAssembly {
    let mut a = SessionRuntimeAssembly::host(LiveRegistry::new(Arc::new(Effects), 1024, 60));
    a.executions = Some(exec);
    a
}
async fn host(dir: &Path, audit: Arc<Audit>) -> Arc<BrokerExecutionRuntime> {
    let mut o = RuntimeOptions::new(dir.into(), json!({}), Arc::new(|_| None));
    o.activity = Some(audit.clone());
    o.factory = audit;
    BrokerExecutionRuntime::open(o).await.unwrap()
}
fn record() -> Value {
    json!({"id":ID,"executor":"host","provider":"codex","generation":1,"cwd":"/source","kind":"worker"})
}
async fn launch(
    exec: Arc<ExecutionCoordinator>,
    r: &mut Value,
    a: &Audit,
) -> Result<RuntimeHandle> {
    assembly(exec)
        .spawn_prepared_launch(&Provider("codex"), r, LaunchPlan::default(), a)
        .await
}
#[tokio::test]
async fn journal_bytes_guard_order_failure_exit_and_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let audit = Arc::new(Audit::default());
    let runtime = host(root, audit.clone()).await;
    let e = runtime.executions.clone();
    let mut worker = record();
    let h = launch(e.clone(), &mut worker, &audit).await.unwrap();
    let mut guest = json!({"id":BROKER,"generation":1,"executor":CONTAINER,"cwd":"/source"});
    assert_eq!(
        launch(e.clone(), &mut guest, &audit)
            .await
            .err()
            .unwrap()
            .code,
        "EXECUTOR_UNAVAILABLE"
    );
    assert_eq!(guest["execution"]["executor"], CONTAINER);
    let path = root.join("worker-executions.jsonl");
    let mut actual = file(&path);
    let raw = text(&actual["body"]);
    let mut body = raw.replace(runtime.broker_id(), "BROKER");
    for line in raw.lines() {
        let row = parse(line).unwrap();
        body = body.replace(text(&row["ref"]["executionId"]), "EXEC");
        for key in ["updatedAt", "cleanupEligibleAt"] {
            if let Some(t) = row[key].as_str() {
                assert!(jsjson::date_parse_ms(t).is_some());
                body = body.replace(t, "CLOCK");
            }
        }
    }
    actual["body"] = body.into();
    assert_eq!(actual, golden(root)["journal"]);
    assert_eq!(
        launch(e.clone(), &mut worker, &audit)
            .await
            .err()
            .unwrap()
            .code,
        "EXECUTION_NOT_QUIESCENT"
    );
    let old = worker["execution"].clone();
    h.kill(None).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while e.store.get(ID).unwrap()["phase"] != "stopped" {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    worker["generation"] = 2.into();
    audit.reject.store(true, Ordering::Release);
    assert_eq!(
        launch(e.clone(), &mut worker, &audit)
            .await
            .err()
            .unwrap()
            .code,
        "ADMISSION_DENIED"
    );
    assert_eq!(worker["execution"]["executionId"], old["executionId"]);
    assert_eq!(e.store.get(ID).unwrap()["failure"], "start");
    assert!(!audit.held.load(Ordering::Acquire));
    runtime.close().await;
    assert_eq!(
        launch(e.clone(), &mut worker, &audit)
            .await
            .err()
            .unwrap()
            .code,
        "EXECUTION_ADMISSION_CLOSED"
    );
}
#[tokio::test]
async fn fifo_cancel_and_ticket_release_are_generation_safe() {
    let live = LiveHealth::default();
    let q = ExecutionSlotScheduler::new(1, live.clone()).unwrap();
    let token = CancellationToken::new();
    let first = q.reserve("a", &token).await.unwrap();
    let cancel = CancellationToken::new();
    let mut second = Box::pin(q.reserve("b", &cancel));
    let mut third = Box::pin(q.reserve("c", &token));
    assert!(futures::poll!(&mut second).is_pending());
    assert!(futures::poll!(&mut third).is_pending());
    assert_eq!(
        q.snapshot(),
        json!({"capacity":1,"running":["a"],"queued":["b","c"]})
    );
    let generation = live.generation();
    cancel.cancel();
    assert_eq!(
        second.await.err().unwrap().code,
        "EXECUTION_QUEUE_CANCELLED"
    );
    assert!(live.generation() > generation);
    drop(first);
    let c = third.await.unwrap();
    q.release("c");
    let _new = q.reserve("c", &token).await.unwrap();
    drop(c);
    assert_eq!(q.snapshot()["running"], json!(["c"]));
    assert_eq!(
        q.reserve("c", &token).await.err().unwrap().code,
        "EXECUTION_SLOT_ALREADY_RESERVED"
    );
}
async fn call(r: &MethodRegistry, name: &str) -> Value {
    let request = json!({"type":"request","id":1,"method":name,"params":{}});
    let (conn, _) = Connection::new();
    let frame = JsonlDecoder::parse(encode(&request).unwrap().as_bytes()).unwrap();
    match r.dispatch(&conn, frame).await {
        ServerFrame::Response { outcome, .. } => outcome.unwrap(),
        _ => panic!(),
    }
}
#[tokio::test]
async fn writable_health_tracks_changes_independent_of_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let paths = AppPaths {
        app_state_directory: root.into(),
        broker_socket_path: root.join("unused"),
    };
    let mut registry = MethodRegistry::for_state_mode(&paths, None, true).unwrap();
    let audit = Arc::new(Audit::default());
    let mut runtime = host(root, audit.clone()).await;
    let live = runtime.live_health();
    let client = OrbStackClient::new("unix:///unused".into(), Arc::new(Git::default())).unwrap();
    let backend = Arc::new(
        OrbStackExecutor::new(
            client,
            backend::profile(),
            Arc::new(backend::Context(Value::Null)),
            audit.clone(),
            root.into(),
            0,
            live.clone(),
        )
        .unwrap(),
    );
    Arc::get_mut(&mut runtime).unwrap().container = Some(backend.clone());
    runtime.install_health(&mut registry);
    let method = "execution.health";
    for _ in 0..2 {
        assert_eq!(call(&registry, method).await["slots"]["running"], json!([]));
    }
    let slot = backend
        .slots
        .reserve("a", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        call(&registry, method).await["slots"]["running"],
        json!(["a"])
    );
    drop(slot);
    live.failure();
    assert_eq!(call(&registry, method).await["failures"], 1);
    let telemetry = "telemetry.health";
    assert_eq!(call(&registry, telemetry).await, json!({"enabled":false}));
    for n in 1..4 {
        live.publish_telemetry(json!({"queued":n,"dropped":0,"budget":{"day":"today","used":n}}));
        for _ in 0..2 {
            assert_eq!(call(&registry, telemetry).await["queued"], n);
        }
    }
    let _h = launch(runtime.executions.clone(), &mut record(), &audit)
        .await
        .unwrap();
    assert_eq!(
        call(&registry, method).await["records"][0]["phase"],
        "running"
    );
    runtime.close().await;
}
#[tokio::test]
async fn direct_host_refusal_and_job_policy() {
    let host = HostExecutor::new(Arc::new(Audit::default()));
    let i = ExecutionLaunchInput {
        record: record(),
        identity: Value::Null,
        request: json!({"executor":CONTAINER}),
        launch: Default::default(),
        signal: CancellationToken::new(),
    };
    assert_eq!(
        host.prepare(i).await.err().unwrap().code,
        "EXECUTOR_MISMATCH"
    );
    assert_eq!(
        resolve_worker_execution(
            &json!({"kind":"orchestrator","executor":CONTAINER}),
            &Value::Null
        )
        .unwrap_err()
        .code,
        "ORCHESTRATOR_EXECUTOR_UNSUPPORTED"
    );
    assert_eq!(
        resolve_worker_execution(&json!({"executionProfile":"no"}), &Value::Null)
            .unwrap_err()
            .code,
        "EXECUTION_PROFILE_REFUSED"
    );
    use crate::store::jobs::Adapter;
    struct Jobs;
    impl Adapter for Jobs {
        fn dispatch(&self, _: &Value) -> std::result::Result<(), String> {
            Ok(())
        }
        fn cancel(&self, _: &Value) -> crate::store::Result<Value> {
            Ok(true.into())
        }
    }
    let jobs = JobExecutionPolicy {
        adapter: Box::new(Jobs),
        policy: json!({"defaultExecutor":CONTAINER}),
    };
    assert_eq!(
        jobs.dispatch(&json!({"request":{}})).unwrap_err(),
        "JOB_EXECUTOR_UNSUPPORTED"
    );
    jobs.dispatch(&json!({"request":{"executor":"host"}}))
        .unwrap();
    assert_eq!(jobs.cancel(&Value::Null).unwrap(), true);
}

/// Alternate existing writable registry hits and live generation hits in the
/// same process. Excludes parsing, encoding, startup and all socket transport.
#[tokio::test]
#[ignore = "manual dispatch timing"]
async fn compare_warm_health_dispatch() {
    use crate::protocol::{ClientFrame, RequestFrame};
    let root = tempfile::tempdir().unwrap();
    let live_root = tempfile::tempdir().unwrap();
    let registry = |root: &Path| {
        MethodRegistry::for_state_mode(
            &AppPaths {
                app_state_directory: root.into(),
                broker_socket_path: root.join("unused"),
            },
            None,
            true,
        )
        .unwrap()
    };
    let prior = registry(root.path());
    let mut live = registry(live_root.path());
    let runtime = host(live_root.path(), Arc::new(Audit::default())).await;
    runtime.install_health(&mut live);
    let (conn, _rx) = Connection::new();
    for method in ["execution.health", "telemetry.health"] {
        assert_eq!(call(&prior, method).await, call(&live, method).await);
        let mut data = [Vec::new(), Vec::new()];
        for i in 0..11000 {
            for j in [i % 2, 1 - i % 2] {
                let registry = [&prior, &live][j];
                let request = ClientFrame::Request(RequestFrame {
                    id: 1,
                    method: method.into(),
                    params: serde_json::value::RawValue::from_string("{}".into()).unwrap(),
                });
                let start = std::time::Instant::now();
                let result = registry.dispatch(&conn, request).await;
                let elapsed = start.elapsed().as_nanos();
                std::hint::black_box(result);
                if i >= 1000 {
                    data[j].push(elapsed)
                }
            }
        }
        for (label, mut samples) in ["base", "live"].into_iter().zip(data) {
            samples.sort_unstable();
            eprintln!(
                "{method} {label} p50={}ns p99={}ns",
                samples[5000], samples[9900]
            );
        }
    }
    runtime.close().await;
}

#[tokio::test]
async fn host_reservation_is_per_execution_and_cancel_safe() {
    struct Pending;
    impl SessionRuntimeAdapter for Pending {
        fn create<'a>(&'a self, _: &'a ProviderLaunchSpec, _: usize) -> Task<'a, RuntimeHandle> {
            Box::pin(std::future::pending())
        }
    }
    let h = HostExecutor::new(Arc::new(Pending));
    let launch = |id: &str| {
        h.start(
            PreparedExecution {
                reference: json!({"executionId":id,"executor":"host"}),
                launch: Default::default(),
            },
            512,
        )
    };
    let mut pending = launch(ID);
    assert!(futures::poll!(&mut pending).is_pending());
    let mut other = launch(EXEC);
    assert!(futures::poll!(&mut other).is_pending());
    for id in [ID, EXEC] {
        let mut duplicate = launch(id);
        let std::task::Poll::Ready(Err(e)) = futures::poll!(&mut duplicate) else {
            panic!("duplicate wasn't refused")
        };
        assert_eq!(e.code, "EXECUTION_ALREADY_RUNNING");
    }
    drop(pending);
    let mut retry = launch(ID);
    assert!(futures::poll!(&mut retry).is_pending());
}
