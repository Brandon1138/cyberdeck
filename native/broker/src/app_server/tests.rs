use super::*;
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    sync::mpsc,
    time::{Duration, timeout},
};

static GOLD: LazyLock<Value> = LazyLock::new(|| {
    jsjson::parse(include_str!("../../tests/oracles/rt-edges/expected.json")).unwrap()["server"]
        .take()
});
fn env(key: &str) -> Environment {
    GOLD[key]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().into()))
        .collect()
}
fn line(v: &Value) -> Vec<u8> {
    format!("{}\n", jsjson::stringify(v).unwrap()).into_bytes()
}
#[derive(Default)]
struct Log {
    command: Mutex<Option<Value>>,
    writes: Mutex<Vec<String>>,
    closes: AtomicUsize,
}
struct Fake {
    events: mpsc::Receiver<Event>,
    log: Arc<Log>,
}
impl AppServerProcessHandle for Fake {
    fn write(&mut self, frame: String) -> Result<()> {
        self.log.writes.lock().push(frame);
        Ok(())
    }
    fn next(&mut self) -> BoxFuture<'_, Event> {
        Box::pin(async move {
            self.events
                .recv()
                .await
                .unwrap_or_else(|| Event::Error("closed".into()))
        })
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        self.log.closes.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}
struct Spawn(Mutex<Option<Fake>>);
impl AppServerSpawn for Spawn {
    fn spawn(&self, cmd: AppServerCommand) -> Result<Box<dyn AppServerProcessHandle>> {
        let fake = self.0.lock().take().unwrap();
        let env = Value::Object(cmd.env.into_iter().map(|(k, v)| (k, v.into())).collect());
        *fake.log.command.lock() =
            Some(json!({"executable":cmd.executable,"args":cmd.args,"cwd":cmd.cwd,"env":env}));
        Ok(Box::new(fake))
    }
}
struct Harness {
    adapter: AppServerJobDispatchAdapter,
    input: mpsc::Sender<Event>,
    reports: mpsc::Receiver<Value>,
    log: Arc<Log>,
}
impl Harness {
    fn new(options: Options) -> Self {
        let log = Arc::new(Log::default());
        let (input, events) = mpsc::channel(16);
        let spawn = Arc::new(Spawn(Mutex::new(Some(Fake {
            events,
            log: log.clone(),
        }))));
        let options = Options {
            spawn,
            source_environment: Some(env("source")),
            sources: Sources::new(|| GOLD["now"].as_str().unwrap().into(), String::new),
            ..options
        };
        let adapter = AppServerJobDispatchAdapter::new(options, Handle::current()).unwrap();
        let (tx, reports) = mpsc::channel(1);
        let _unsubscribe = adapter.on_report(move |r| tx.try_send(r.clone()).unwrap());
        Self {
            adapter,
            input,
            reports,
            log,
        }
    }
    fn send(&self, event: Event) {
        self.input.try_send(event).unwrap()
    }
    fn replies(&self, replies: &Value) {
        for v in replies.as_array().unwrap() {
            self.send(Event::Stdout(line(v)))
        }
    }
    async fn dispatch(&self) -> Result<Value> {
        self.adapter.dispatch(&GOLD["input"]).await
    }
    async fn begin(&self) {
        self.replies(&GOLD["replies"]);
        let accepted = self.dispatch().await.unwrap();
        assert_eq!(accepted, GOLD["accepted"]);
    }
    async fn report(&mut self) -> Value {
        let report = timeout(Duration::from_secs(8), self.reports.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(self.adapter.active_job_count(), 0);
        assert_eq!(self.log.closes.load(Ordering::SeqCst), 1);
        report
    }
}

#[tokio::test]
async fn typescript_argv_handshake_progress_and_report_bytes() {
    let mut h = Harness::new(Options::default());
    let progress = Arc::new(Mutex::new(vec![]));
    let events = progress.clone();
    let unsubscribe = h
        .adapter
        .on_progress(move |event| events.lock().push(event.clone()));
    h.begin().await;
    assert_eq!(h.log.command.lock().as_ref().unwrap(), &GOLD["command"]);
    assert_eq!(json!(*h.log.writes.lock()), GOLD["writes"]);
    assert!(
        h.dispatch()
            .await
            .unwrap_err()
            .message
            .contains("already dispatched")
    );
    let bytes = GOLD["events"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(line)
        .collect::<Vec<_>>();
    let split = bytes.iter().position(|b| *b == 0xf0).unwrap() + 2;
    h.send(Event::Stdout(bytes[..split].to_vec()));
    h.send(Event::Stdout(bytes[split..].to_vec()));
    assert_eq!(line(&h.report().await), line(&GOLD["report"]));
    assert_eq!(line(&json!(*progress.lock())), line(&GOLD["progress"]));
    unsubscribe();
    assert_eq!(
        h.adapter.cancel(&GOLD["input"])["code"],
        "JOB_ALREADY_TERMINAL"
    );
}
#[test]
fn protocol_bounds_and_node_diagnostics() {
    for case in GOLD["errors"].as_array().unwrap() {
        let mut decoder = AppServerJsonDecoder::default();
        let e = decoder
            .push(case["raw"].as_str().unwrap().as_bytes())
            .and_then(|_| decoder.flush())
            .err()
            .unwrap();
        assert_eq!(e.code, case["code"]);
        assert_eq!(e.message, case["message"]);
    }
    let mut decoder = AppServerJsonDecoder::new(4).unwrap();
    assert_eq!(
        decoder.push(b"{}\r\n\n12345").err().unwrap().code,
        "FRAME_TOO_LARGE"
    );
    assert!(AppServerJsonDecoder::new(0).is_err());
    let mut decoder = AppServerJsonDecoder::default();
    let deep = format!(
        "{{\"id\":1,\"ignored\":{}0{}}}\n",
        "[".repeat(5000),
        "]".repeat(5000)
    );
    assert_eq!(decoder.push(deep.as_bytes()).unwrap().len(), 1)
}
#[test]
fn launch_allowlist_and_optional_policy() {
    let mut source = env("environment");
    source.insert("TMUX".into(), "drop".into());
    let environment =
        default_job_launch_environment(&source, "codex", &GOLD["input"]["request"], true);
    assert_eq!(environment, env("environment"));
    let text = default_apply_worker_mode("test", Some("caveman"), Some("/dev/null".into()));
    assert_eq!(text, GOLD["caveman"]);
    assert_eq!(
        default_apply_worker_mode(&text, Some("caveman"), None),
        text
    );
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("test.md");
    std::fs::write(&path, "---\nname: test\n---\n policy \n").unwrap();
    let text = default_apply_worker_mode("test", Some("caveman"), Some(path));
    assert!(text.ends_with("\n\npolicy\n\nWORKER TASK\ntest"));
}
#[tokio::test]
async fn refuses_mismatched_negotiation_and_invalid_input() {
    for (i, key, v) in [
        (0, "userAgent", json!("codex 0.145")),
        (1, "cwd", json!("/other")),
        (1, "sandbox", json!({"type":"readOnly"})),
        (1, "model", json!("other")),
        (1, "approvalsReviewer", json!("other")),
        (1, "approvalPolicy", json!("never")),
    ] {
        let h = Harness::new(Options::default());
        let mut replies = GOLD["replies"].clone();
        replies[i]["result"][key] = v;
        h.replies(&replies);
        assert_eq!(h.dispatch().await.unwrap_err().code, "PROTOCOL_MISMATCH");
        assert_eq!(h.log.writes.lock().len(), if i == 0 { 1 } else { 3 });
        assert_eq!(h.log.closes.load(Ordering::SeqCst), 1);
        assert_eq!(h.adapter.active_job_count(), 0);
    }
    let h = Harness::new(Options::default());
    let mut input = GOLD["input"].clone();
    input["request"]["provider"] = "other".into();
    assert!(h.adapter.dispatch(&input).await.is_err());
    assert_eq!(h.adapter.cancel(&input)["code"], "JOB_NOT_FOUND");
    input["request"]["provider"] = "codex".into();
    input["request"]["cwd"] = "relative".into();
    assert!(h.adapter.dispatch(&input).await.is_err());
    assert!(h.log.command.lock().is_none());
}
#[tokio::test]
async fn cancel_and_deadlines() {
    let mut h = Harness::new(Options::default());
    h.begin().await;
    let mut cancel = GOLD["input"].clone();
    cancel["reason"] = "operator".into();
    assert_eq!(h.adapter.cancel(&cancel)["accepted"], true);
    h.send(Event::Stdout(line(&json!({"method":"turn/completed","params":{"turn":{"id":"turn-1","status":"interrupted"}}}))));
    assert_eq!(
        h.report().await["result"],
        json!({"outcome":"cancelled","reason":"operator"})
    );
    assert_eq!(
        h.log.writes.lock()[4],
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/interrupt\",\"params\":{\"threadId\":\"thread-1\",\"turnId\":\"turn-1\"}}\n"
    );
    let mut h = Harness::new(Options {
        timeout_ms: Some(5),
        ..Default::default()
    });
    h.begin().await;
    assert_eq!(h.report().await["result"]["outcome"], "timedOut");
    assert!(h.log.writes.lock()[4].contains("turn/interrupt"));
    let h = Harness::new(Options {
        request_timeout_ms: 5,
        ..Default::default()
    });
    assert_eq!(h.dispatch().await.unwrap_err().code, "REQUEST_TIMEOUT");
}
#[tokio::test]
async fn output_limits_and_interrupted_exits() {
    for event in [Event::Stdout(vec![0; 65]), Event::Stderr(vec![0; 65])] {
        let h = Harness::new(Options {
            max_output_bytes: 64,
            ..Default::default()
        });
        h.send(event);
        assert_eq!(
            h.dispatch().await.unwrap_err().code,
            "OUTPUT_LIMIT_EXCEEDED"
        );
    }
    for (event, code) in [
        (Event::Stdout(b"not-json\n".to_vec()), "DISPATCH_REJECTED"),
        (Event::Error("broken".into()), "RUNTIME_INTERRUPTED"),
        (
            Event::Exit {
                code: Some(3),
                signal: None,
            },
            "RUNTIME_INTERRUPTED",
        ),
    ] {
        let mut h = Harness::new(Options::default());
        h.begin().await;
        h.send(Event::Stderr(b" fixture boom ".to_vec()));
        h.send(event);
        let report = h.report().await;
        assert_eq!(report["result"]["error"]["code"], code);
        assert!(
            report["result"]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("correlationId=")
        );
    }
}

#[tokio::test]
async fn real_stdio_with_only_a_shell_fixture() {
    let command = AppServerCommand {
        executable: "/bin/sh",
        args: vec!["-c", "IFS= read -r line; printf '%s\\n' \"$line\""],
        cwd: "/".into(),
        env: Environment::new(),
    };
    let mut child = tokio::task::spawn_blocking(|| StdioSpawn.spawn(command))
        .await
        .unwrap()
        .unwrap();
    child.write("{}\n".into()).unwrap();
    let event = timeout(Duration::from_secs(5), child.next()).await.unwrap();
    assert!(matches!(event,Event::Stdout(bytes) if bytes==b"{}\n"));
    child.close().await;
}

#[derive(Default)]
struct Leases {
    log: Mutex<Vec<&'static str>>,
    fail: std::sync::atomic::AtomicBool,
}
impl LeasePort for Leases {
    fn acquire(&self, params: &Value) -> store::Result<Value> {
        assert_eq!(params["holderJobId"], GOLD["input"]["jobId"]);
        self.log.lock().push("acquire");
        Ok(json!({}))
    }
    fn renew(&self, _: &Value, _: u64) -> store::Result<Value> {
        self.log.lock().push("renew");
        if self.fail.load(Ordering::SeqCst) {
            return Err(store::StoreError::Invalid("lease lost"));
        }
        Ok(json!({}))
    }
    fn release(&self, _: &Value) -> store::Result<()> {
        self.log.lock().push("release");
        Ok(())
    }
}
#[tokio::test]
async fn heartbeat_loss_interrupts_and_releases_once() {
    let leases = Arc::new(Leases::default());
    let mut h = Harness::new(Options {
        lease_manager: Some(leases.clone()),
        lease_ttl_ms: Some(20),
        ..Default::default()
    });
    h.begin().await;
    leases.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        h.report().await["result"]["error"]["code"],
        "RUNTIME_INTERRUPTED"
    );
    let log = leases.log.lock();
    assert_eq!(log[0], "acquire");
    assert!(log.contains(&"renew"));
    assert_eq!(log.iter().filter(|v| **v == "release").count(), 1);
}

#[tokio::test]
async fn artifact_written_only_on_completion_or_failure_reported() {
    for limit in [1, 100] {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArtifactStore::new(dir.path()).with_limits(limit, 100));
        let mut h = Harness::new(Options {
            artifact_store: Some(store.clone()),
            ..Default::default()
        });
        h.begin().await;
        h.replies(&GOLD["events"]);
        let report = h.report().await;
        if limit == 1 {
            assert_eq!(report["result"]["error"]["code"], "DISPATCH_REJECTED");
            continue;
        }
        let descriptor = &report["result"]["artifacts"][0];
        assert_eq!(descriptor["name"], "codex-result.txt");
        assert_eq!(store.resolve(descriptor).unwrap(), "A😀\nB".as_bytes());
    }
}

#[tokio::test]
async fn control_plane_adapter_matches_durable_typescript_tree() {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};
    fn tree(root: &Path, dir: &Path, files: &mut Vec<Value>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_str().unwrap();
            let info = path.metadata().unwrap();
            let mut item = json!({"path":relative,"mode":info.permissions().mode()&0o777});
            if info.is_file() {
                item["body"] = fs::read_to_string(&path).unwrap().into()
            }
            files.push(item);
            if info.is_dir() {
                tree(root, &path, files)
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let serial = AtomicUsize::new(100);
    let sources = Sources::new(
        || GOLD["now"].as_str().unwrap().into(),
        move || {
            format!(
                "10000000-0000-4000-8000-{:012}",
                serial.fetch_add(1, Ordering::SeqCst)
            )
        },
    );
    let manager = WorktreeLeaseManager::new(&root, sources.clone());
    let mut h = Harness::new(Options {
        lease_manager: Some(Arc::new(Mutex::new(manager))),
        artifact_store: Some(Arc::new(ArtifactStore::new(&root).with_sources(sources))),
        ..Default::default()
    });
    let mut replies = GOLD["replies"].clone();
    let mut input = GOLD["input"].clone();
    let path = root.to_str().unwrap();
    input["request"]["cwd"] = path.into();
    replies[1]["result"]["cwd"] = path.into();
    h.replies(&replies);
    let adapter = h.adapter.clone();
    tokio::task::spawn_blocking(move || jobs::Adapter::dispatch(&adapter, &input))
        .await
        .unwrap()
        .unwrap();
    h.replies(&GOLD["events"]);
    let terminal = h.report().await;
    let mut files = vec![];
    tree(&root, &root, &mut files);
    files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let disk = jsjson::stringify(&json!({"terminal":terminal,"files":files}))
        .unwrap()
        .replace(path, "/fixture");
    assert_eq!(disk, jsjson::stringify(&GOLD["disk"]).unwrap());
}

struct Refused;
impl AppServerSpawn for Refused {
    fn spawn(&self, _: AppServerCommand) -> Result<Box<dyn AppServerProcessHandle>> {
        Err(Error::plain("fixture spawn error"))
    }
}
#[tokio::test]
async fn spawn_refusal_releases_before_rejecting_dispatch() {
    let leases = Arc::new(Leases::default());
    let options = Options {
        spawn: Arc::new(Refused),
        source_environment: Some(env("source")),
        lease_manager: Some(leases.clone()),
        ..Default::default()
    };
    let adapter = AppServerJobDispatchAdapter::new(options, Handle::current()).unwrap();
    assert_eq!(
        adapter.dispatch(&GOLD["input"]).await.unwrap_err().message,
        "fixture spawn error"
    );
    assert_eq!(&*leases.log.lock(), &["acquire", "release"]);
    assert_eq!(adapter.active_job_count(), 0);
}

#[tokio::test]
async fn pending_rpc_error_and_partial_disconnect() {
    let h = Harness::new(Options::default());
    h.send(Event::Stdout(line(
        &json!({"id":1,"error":{"message":"setup failed"}}),
    )));
    assert_eq!(
        h.dispatch().await.unwrap_err().message,
        "App Server initialize failed: setup failed"
    );
    let mut h = Harness::new(Options::default());
    h.begin().await;
    h.send(Event::Stdout(b"{".to_vec()));
    h.send(Event::Exit {
        code: None,
        signal: Some("SIGTERM".into()),
    });
    let report = h.report().await;
    assert_eq!(report["result"]["error"]["code"], "RUNTIME_INTERRUPTED");
    assert!(
        report["result"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("partial 1-byte frame")
    );
}
