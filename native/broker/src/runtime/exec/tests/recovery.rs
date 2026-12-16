use super::*;
use tokio::sync::Notify;
struct Backend {
    status: Mutex<&'static str>,
    calls: Mutex<Vec<&'static str>>,
    waiting: Notify,
    wait: AtomicBool,
    fail: AtomicBool,
}
impl Backend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new("running"),
            calls: Default::default(),
            waiting: Notify::new(),
            wait: AtomicBool::new(false),
            fail: AtomicBool::new(false),
        })
    }
}
impl WorkerExecutionPort for Backend {
    fn prepare(&self, i: ExecutionLaunchInput) -> Task<'_, PreparedExecution> {
        Box::pin(async move {
            assert_eq!(i.record["execution"], i.identity);
            self.calls.lock().push("prepare");
            if self.wait.load(Ordering::Acquire) {
                self.waiting.notify_one();
                i.signal.cancelled().await;
                check(&i.signal)?;
            }
            let mut r = i.identity;
            r["workspaceId"] = "/clone".into();
            r["backendId"] = "b".repeat(64).into();
            Ok(PreparedExecution {
                reference: r,
                launch: i.launch,
            })
        })
    }
    fn start(&self, _: PreparedExecution, _: usize) -> Task<'_, RuntimeHandle> {
        Box::pin(async {
            self.calls.lock().push("start");
            Ok(Arc::new(Process::default()) as RuntimeHandle)
        })
    }
    fn inspect(&self, r: Value) -> Task<'_, Value> {
        Box::pin(async move {
            self.calls.lock().push("inspect");
            Ok(json!({"ref":r,"state":*self.status.lock()}))
        })
    }
    fn stop(&self, r: Value, force: bool) -> Task<'_, Value> {
        Box::pin(async move {
            self.calls.lock().push(if force { "kill" } else { "stop" });
            if self.fail.load(Ordering::Acquire) {
                return Err(err("STOP_FAILED"));
            }
            *self.status.lock() = "stopped";
            Ok(json!({"ref":r,"state":"stopped","guestExitCode":137,"oomKilled":true}))
        })
    }
    fn collect(&self, _: Value) -> Task<'_, CollectedExecution> {
        Box::pin(async {
            self.calls.lock().push("collect");
            Ok(CollectedExecution {
                complete: true,
                manifest_ref: "evidence".into(),
            })
        })
    }
    fn destroy(&self, _: Value) -> Task<'_> {
        Box::pin(async {
            self.calls.lock().push("destroy");
            Ok(())
        })
    }
}
async fn coordinator(root: &Path, b: &Arc<Backend>) -> Arc<ExecutionCoordinator> {
    let store = ExecutionStore::open(root.into(), Default::default(), None)
        .await
        .unwrap();
    let ctx = backend::Context(
        json!({"workspace":{"hostPath":"/clone","source":"/source","branch":"branch","baseCommit":"commit"}}),
    );
    let exec = Arc::new(ExecutionCoordinator::new(
        store,
        b.clone(),
        Some(b.clone()),
        Some(Arc::new(ctx)),
        Value::Null,
        60000,
    ));
    exec.reachable.store(true, Ordering::Release);
    exec
}
struct Hook;
impl LaunchHooks for Hook {
    fn before_spawn<'a>(&'a self, r: &'a Value) -> Task<'a> {
        Box::pin(async move {
            assert_eq!(r["cwd"], "/clone");
            assert_eq!(r["execution"]["workspaceId"], "/clone");
            assert_eq!(r["workspace"]["repositoryPath"], "/source");
            assert_eq!(r["execution"]["backendId"], "b".repeat(64));
            Ok(())
        })
    }
}
async fn launch(exec: Arc<ExecutionCoordinator>) -> Result<RuntimeHandle> {
    let mut assembly = SessionRuntimeAssembly::host(LiveRegistry::new(Arc::new(Effects), 1024, 60));
    assembly.executions = Some(exec);
    let mut r = json!({"id":ID,"kind":"worker","provider":"codex","executor":CONTAINER,"cwd":"/source","generation":1});
    assembly
        .spawn_prepared_launch(&Provider("codex"), &mut r, LaunchPlan::default(), &Hook)
        .await
}
#[tokio::test]
async fn admission_busy_cancel_and_close_wait_for_failed_record() {
    for close in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let b = Backend::new();
        b.wait.store(true, Ordering::Release);
        let e = coordinator(dir.path(), &b).await;
        let pending = tokio::spawn(launch(e.clone()));
        b.waiting.notified().await;
        assert_eq!(
            launch(e.clone()).await.err().unwrap().code,
            "EXECUTION_BUSY"
        );
        assert_eq!(e.store.get(ID).unwrap()["phase"], "preparing");
        if close {
            e.close_admission().await
        } else {
            assert!(e.cancel_start(ID))
        }
        assert_eq!(
            pending.await.unwrap().err().unwrap().code,
            if close {
                "EXECUTION_ADMISSION_CLOSED"
            } else {
                "EXECUTION_QUEUE_CANCELLED"
            }
        );
        assert_eq!(e.store.get(ID).unwrap()["phase"], "failed");
        assert_eq!(*b.calls.lock(), ["prepare", "kill"]);
        assert!(!e.cancel_start(ID));
    }
}
#[tokio::test]
async fn renew_replaces_due_snapshot_timeout_stop_and_retirement_order() {
    let dir = tempfile::tempdir().unwrap();
    let b = Backend::new();
    let e = coordinator(dir.path(), &b).await;
    let _h = launch(e.clone()).await.unwrap();
    let later = now() + 120000;
    let before = e.store.due(Sweep::Timeout, Some(later)).remove(0);
    let mut malformed = (*before).clone();
    malformed["renewedLeaseExpiresAt"] = "2099-01-01T10:11Z".into();
    assert_eq!(
        e.store.put(&malformed).await.unwrap_err().code,
        "INVALID_REQUEST"
    );
    assert!(e.store.still_due(Sweep::Timeout, &before, Some(later)));
    let t = iso(later);
    assert_eq!(e.renew_attempt(ID, &t).await.unwrap(), "renewed");
    assert_eq!(e.renew_attempt(ID, &t).await.unwrap(), "not-running");
    assert!(!e.store.still_due(Sweep::Timeout, &before, Some(later)));
    e.expire_attempts(Some(later)).await.unwrap();
    let stopped = e.store.get(ID).unwrap();
    assert_eq!(stopped["failure"], "timeout");
    assert_eq!(
        stopped["guestOutcome"],
        json!({"exitCode":137,"oomKilled":true})
    );
    assert!(e.store.next_deadline(Sweep::Timeout).is_none());
    e.retire(ID).await.unwrap();
    e.retire(ID).await.unwrap();
    assert_eq!(
        *b.calls.lock(),
        ["prepare", "start", "stop", "stop", "collect", "destroy"]
    );
    assert_eq!(e.store.get(ID).unwrap()["phase"], "destroyed");
    assert_eq!(
        launch(e.clone()).await.err().unwrap().code,
        "EXECUTION_RETIRED"
    );
    let path = dir.path().join("worker-executions.jsonl");
    let journal = fs::read_to_string(path).unwrap();
    let phases: Vec<_> = journal
        .lines()
        .map(|line| parse(line).unwrap()["phase"].clone())
        .collect();
    assert_eq!(
        phases,
        [
            "preparing",
            "ready",
            "running",
            "running",
            "stopping",
            "stopped",
            "stopping",
            "collecting",
            "retained",
            "destroyed"
        ]
    );
}
#[tokio::test]
async fn timeout_failure_defers_only_same_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let b = Backend::new();
    let e = coordinator(dir.path(), &b).await;
    let _h = launch(e.clone()).await.unwrap();
    let later = now() + 120000;
    b.fail.store(true, Ordering::Release);
    e.expire_attempts(Some(later)).await.unwrap();
    let failed = e.store.get(ID).unwrap();
    assert_eq!(failed["cleanupFailed"], true);
    assert!(e.store.due(Sweep::Timeout, Some(later)).is_empty());
    assert!(e.store.next_deadline(Sweep::Cleanup).is_some());
    e.store.put(&failed).await.unwrap();
    assert_eq!(e.store.due(Sweep::Timeout, Some(later)).len(), 1);
    b.fail.store(false, Ordering::Release);
    e.expire_attempts(Some(later)).await.unwrap();
    assert_eq!(e.store.get(ID).unwrap()["phase"], "stopped");
}
#[tokio::test]
async fn restart_unreachable_retains_evidence_and_never_admits_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let b = Backend::new();
    let e = coordinator(dir.path(), &b).await;
    let h = launch(e.clone()).await.unwrap();
    let prior = e.store.get(ID).unwrap();
    let exec_id = &prior["ref"]["executionId"];
    drop(h);
    drop(e);
    let e = coordinator(dir.path(), &b).await;
    e.reachable.store(false, Ordering::Release);
    *b.status.lock() = "unreachable";
    assert_eq!(
        e.reconcile().await.unwrap()["unreachable"],
        json!([exec_id])
    );
    assert_eq!(*e.store.get(ID).unwrap(), *prior);
    *b.status.lock() = "running";
    assert_eq!(e.reconcile().await.unwrap()["stopped"], json!([exec_id]));
    assert_eq!(e.store.get(ID).unwrap()["phase"], "stopped");
    *b.status.lock() = "absent";
    assert_eq!(e.reconcile().await.unwrap()["absent"], json!([exec_id]));
    assert_eq!(e.store.get(ID).unwrap()["failure"], "recovery");
    assert_eq!(
        *b.calls.lock(),
        ["prepare", "start", "inspect", "inspect", "stop", "inspect"]
    );
}

#[tokio::test]
async fn socket_proxy_refuses_non_provider_without_dns_and_closes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let proxy = network::WorkerEgressProxy::listen().await.unwrap();
    let mut client = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, proxy.port))
        .await
        .unwrap();
    client
        .write_all(b"CONNECT example.invalid:443 HTTP/1.1\r\nHost: example.invalid\r\n\r\n")
        .await
        .unwrap();
    let mut result = String::new();
    client.read_to_string(&mut result).await.unwrap();
    assert_eq!(
        result,
        "HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n"
    );
    proxy.close().await;
}
