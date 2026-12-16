use super::*;
use crate::{
    app_server::{
        AppServerCommand, AppServerJobDispatchAdapter, AppServerProcessHandle, AppServerSpawn,
        ArtifactWritePort, Event, Options,
    },
    protocol::{ClientFrame, RequestFrame, ServerFrame},
    server::{Connection, writers},
};
use futures::future::BoxFuture;
use serde_json::json;
use std::{collections::VecDeque, path::Path, sync::LazyLock, time::Duration};
use tokio::{
    sync::{Notify, mpsc},
    time::timeout,
};

static ORACLE: LazyLock<Value> = LazyLock::new(|| {
    jsjson::parse(include_str!(
        "../../../tests/oracles/rt-edges/expected.json"
    ))
    .unwrap()["server"]
        .take()
});
const LIMIT: Duration = Duration::from_secs(3);

struct Process {
    events: mpsc::Receiver<Event>,
    gate: Arc<Port>,
}
impl AppServerProcessHandle for Process {
    fn write(&mut self, _: String) -> app_server::Result<()> {
        self.gate.sent.notify_one();
        Ok(())
    }
    fn next(&mut self) -> BoxFuture<'_, Event> {
        Box::pin(async move {
            self.events
                .recv()
                .await
                .unwrap_or(Event::Error("EOF".into()))
        })
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.gate.closing.notify_one();
            self.gate.release.notified().await;
        })
    }
}
#[derive(Default)]
struct Launch(Mutex<VecDeque<Process>>);
impl AppServerSpawn for Launch {
    fn spawn(&self, _: AppServerCommand) -> app_server::Result<Box<dyn AppServerProcessHandle>> {
        Ok(Box::new(
            self.0.lock().pop_front().expect("unexpected dispatch"),
        ))
    }
}
struct Port {
    events: mpsc::Sender<Event>,
    sent: Notify,
    closing: Notify,
    release: Notify,
}
impl Port {
    fn send(&self, mut events: Value) {
        if events[1]["result"]["sandbox"].is_object() {
            events[1]["result"]["sandbox"]["type"] = "readOnly".into();
        }
        let bytes = events
            .as_array()
            .unwrap()
            .iter()
            .map(|event| jsjson::stringify(event).unwrap() + "\n")
            .collect::<String>();
        self.events
            .try_send(Event::Stdout(bytes.into_bytes()))
            .unwrap();
    }
    fn accept(&self) {
        self.send(ORACLE["replies"].clone());
    }
    fn complete(&self) {
        self.send(ORACLE["events"].clone());
    }
}
struct Harness {
    reg: Arc<MethodRegistry>,
    service: Arc<ControlMethods>,
    launch: Arc<Launch>,
}
impl Harness {
    async fn new(root: &Path, store: Arc<dyn ArtifactWritePort>) -> Self {
        let ctx = Arc::new(ReadContext {
            state_dir: root.to_owned(),
        });
        let mut reg = MethodRegistry::broker(None, || 0);
        crate::methods::agents::register(&mut reg, ctx.clone());
        let service = register(&mut reg, ctx);
        let launch = Arc::new(Launch::default());
        let options = Options {
            spawn: launch.clone(),
            artifact_store: Some(store),
            source_environment: Some(Default::default()),
            ..Default::default()
        };
        let app = AppServerJobDispatchAdapter::new(options, Handle::current()).unwrap();
        let control = service.clone();
        writers::spawn(move || {
            control.start().unwrap();
            let listener = control.reports.listen();
            control
                .reports
                .subscriptions
                .lock()
                .push(app.on_report(move |row| listener(row)));
            control
                .jobs
                .lock()
                .as_mut()
                .unwrap()
                .0
                .register_adapter("codex", Box::new(app));
        })
        .await
        .unwrap();
        Self {
            reg: Arc::new(reg),
            service,
            launch,
        }
    }
    fn process(&self) -> Arc<Port> {
        let (events, rx) = mpsc::channel(4);
        let port = Arc::new(Port {
            events,
            sent: Notify::new(),
            closing: Notify::new(),
            release: Notify::new(),
        });
        self.launch.0.lock().push_back(Process {
            events: rx,
            gate: port.clone(),
        });
        port
    }
    async fn submit(&self, key: &str) -> Value {
        let mut request = ORACLE["input"]["request"].clone();
        request["sandbox"] = "read-only".into();
        self.call(
            "job.submit",
            json!({"request":request,"idempotencyKey":key}),
        )
        .await["job"]
            .take()
    }
    async fn call(&self, method: &str, params: Value) -> Value {
        let frame = ClientFrame::Request(RequestFrame {
            id: 1,
            method: method.into(),
            params: RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
        });
        let ServerFrame::Response { outcome, .. } =
            self.reg.dispatch_ordered(&Connection::new().0, frame).await
        else {
            panic!()
        };
        outcome.unwrap()
    }
    async fn verify(&self, id: &Value, store: &ArtifactStore) {
        let job = timeout(LIMIT, async {
            loop {
                let row = self.call("job.get", json!({"jobId":id})).await;
                if row["record"]["lifecycle"]["status"] == "settled" {
                    break row;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let result = &job["record"]["lifecycle"]["result"];
        assert_eq!(result["outcome"], "completed");
        assert_eq!(result["summary"], ORACLE["report"]["result"]["summary"]);
        assert_eq!(job["usage"], ORACLE["report"]["usage"]);
        assert_eq!(
            store.resolve(&result["artifacts"][0]).unwrap(),
            "A😀\nB".as_bytes()
        );
    }
}

async fn run_isolated() -> bool {
    // The writer counter is process-global. A separate copy of this one
    // test cannot hold up an unrelated drain or be masked by another writer.
    if std::env::var_os("FIX_PROVIDERS_DRAIN_CHILD").is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        let status = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env("FIX_PROVIDERS_DRAIN_CHILD", "1")
            .status()
            .await
            .unwrap();
        assert!(status.success());
        return true;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_cancel_during_close_preserves_completed_artifact_and_usage() {
    if run_isolated().await {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ArtifactStore::new(dir.path()));
    let h = Harness::new(dir.path(), store.clone()).await;
    let port = h.process();
    port.accept();
    let job = h.submit("late").await;
    port.complete();
    timeout(LIMIT, port.closing.notified()).await.unwrap();
    let fenced = timeout(Duration::from_millis(50), writers::drained())
        .await
        .is_err();
    let cancel = h.call("job.cancel", json!({"jobId":job["id"]})).await;
    port.release.notify_one();
    assert_eq!(
        cancel,
        json!({"accepted":false,"jobId":job["id"],"code":"JOB_ALREADY_TERMINAL"})
    );
    h.verify(&job["id"], &store).await;
    assert!(fenced, "writer drain passed a supervisor waiting for close");
}

struct SlowWrite {
    store: ArtifactStore,
    entered: Notify,
    wait: Mutex<std::sync::mpsc::Receiver<()>>,
}
impl ArtifactWritePort for SlowWrite {
    fn write(&self, text: &str, meta: &Value) -> store::Result<Value> {
        self.entered.notify_one();
        self.wait
            .lock()
            .recv_timeout(Duration::from_secs(15))
            .unwrap();
        self.store.write(text, meta)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_retains_report_and_writer_past_five_seconds() {
    if run_isolated().await {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let store = Arc::new(SlowWrite {
        store: ArtifactStore::new(dir.path()),
        entered: Notify::new(),
        wait: Mutex::new(wait),
    });
    let h = Harness::new(dir.path(), store.clone()).await;
    let port = h.process();
    port.accept();
    let job = h.submit("slow").await;
    port.complete();
    port.release.notify_one();
    timeout(LIMIT, store.entered.notified()).await.unwrap();
    let control = h.service.clone();
    let shutdown = tokio::task::spawn_blocking(move || control.shutdown("test"));
    timeout(Duration::from_secs(8), shutdown)
        .await
        .unwrap()
        .unwrap();
    let subscribed = !h.service.reports.subscriptions.lock().is_empty();
    let tracked = timeout(Duration::from_millis(50), writers::drained())
        .await
        .is_err();
    release.send(()).unwrap();
    timeout(LIMIT, writers::drained())
        .await
        .expect("writer never drained");
    assert!(tracked, "writer drain passed a blocked artifact");
    assert!(subscribed, "shutdown discarded the report reservation");
    h.verify(&job["id"], &store.store).await;
    timeout(LIMIT, async {
        while !h.service.reports.subscriptions.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("listeners still attached after final handoff");
}

#[test]
fn constrained_pool_allows_reads_and_cancellation_during_handshake() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let h = Arc::new(Harness::new(dir.path(), Arc::new(ArtifactStore::new(dir.path()))).await);
        let first = h.process();
        first.accept();
        let job = h.submit("one").await;
        let (free, wait) = std::sync::mpsc::channel();
        let (entered, busy) = tokio::sync::oneshot::channel();
        let fixture = tokio::task::spawn_blocking(move || {
            entered.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(8));
        });
        busy.await.unwrap();
        let slow = h.process();
        let other = h.clone();
        let submit = tokio::spawn(async move { other.submit("two").await });
        let responsive = timeout(Duration::from_secs(1), async {
            slow.sent.notified().await;
            let params = json!({"jobId":job["id"]});
            let read = h.call("job.get", params.clone()).await;
            assert_eq!(read["record"]["lifecycle"]["status"], "dispatched");
            assert_eq!(h.call("job.cancel", params).await["accepted"], true);
            let list = h.call("job.list", json!({})).await;
            let queued = &list[1]["record"];
            assert_eq!(queued["lifecycle"]["status"], "queued");
            assert_eq!(
                h.call(
                    "job.cancel",
                    json!({"jobId":queued["id"],"reason":"operator"})
                )
                .await["accepted"],
                true
            );
        })
        .await;
        free.send(()).unwrap();
        fixture.await.unwrap();
        first.release.notify_one();
        slow.release.notify_one();
        // An accepted cancellation closes the second process before it ever
        // replies. Only a stalled implementation needs help unwinding.
        if responsive.is_err() {
            slow.accept();
        }
        let result = timeout(LIMIT, submit).await.unwrap().unwrap();
        responsive.expect("dispatch blocked other operations");
        assert_eq!(
            result["lifecycle"]["result"],
            json!({"outcome":"cancelled","reason":"operator"})
        );
        timeout(LIMIT, slow.closing.notified())
            .await
            .expect("cancel never reached reserved provider");
        timeout(LIMIT, first.closing.notified()).await.unwrap();
    });
}

struct DelayedRegistration {
    waiting: Arc<Notify>,
    resume: Arc<Notify>,
    available: Arc<std::sync::atomic::AtomicBool>,
    cancelled: Arc<Mutex<Vec<Value>>>,
    report: Listener,
}

impl Adapter for DelayedRegistration {
    fn dispatch(&self, _: &Value) -> Result<(), String> {
        panic!("synchronous adapter path")
    }
    fn begin(&self, _: &Value) -> store::jobs::Handshake {
        self.waiting.notify_one();
        let resume = self.resume.clone();
        let available = self.available.clone();
        Box::pin(async move {
            resume.notified().await;
            available.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        })
    }
    fn cancel(&self, request: &Value) -> store::Result<Value> {
        let id = &request["jobId"];
        if !self.available.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(json!({"accepted":false,"jobId":id,"code":"JOB_NOT_FOUND"}));
        }
        self.cancelled.lock().push(request.clone());
        (self.report)(&json!({"jobId":id,"correlationId":request["correlationId"],
            "reportedAt":ORACLE["now"], "result":{"outcome":"cancelled"}}));
        Ok(json!({"accepted":true,"jobId":id}))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_before_handle_registration_is_reconciled_on_acceptance() {
    let dir = tempfile::tempdir().unwrap();
    let h = Arc::new(Harness::new(dir.path(), Arc::new(ArtifactStore::new(dir.path()))).await);
    let waiting = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let adapter = DelayedRegistration {
        waiting: waiting.clone(),
        resume: resume.clone(),
        available: Arc::default(),
        cancelled: cancelled.clone(),
        report: h.service.reports.listen(),
    };
    h.service
        .jobs
        .lock()
        .as_mut()
        .unwrap()
        .0
        .register_adapter("codex", Box::new(adapter));
    let caller = h.clone();
    let task = tokio::spawn(async move { caller.submit("delayed").await });
    timeout(LIMIT, waiting.notified()).await.unwrap();
    let job = timeout(LIMIT, h.submit("delayed")).await.unwrap();
    assert_eq!(job["lifecycle"]["status"], "queued");
    let reply = h
        .call(
            "job.cancel",
            json!({"jobId":job["id"], "reason":"cancel before registration"}),
        )
        .await;
    assert_eq!(reply["accepted"], true);
    resume.notify_one();
    let outcome = timeout(LIMIT, task).await.unwrap().unwrap();
    assert_eq!(
        outcome["lifecycle"]["result"],
        json!({"outcome":"cancelled","reason":"cancel before registration"})
    );
    assert_eq!(cancelled.lock().len(), 1);
    assert_eq!(cancelled.lock()[0]["reason"], "cancel before registration");
    let control = h.service.clone();
    tokio::task::spawn_blocking(move || control.shutdown("test"))
        .await
        .unwrap();
    let snapshot = h.call("job.get", json!({"jobId":job["id"]})).await;
    assert_eq!(snapshot["record"], outcome);
}
