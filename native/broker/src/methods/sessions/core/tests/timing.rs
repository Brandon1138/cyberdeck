mod claude_auto;
mod codex_bootstrap;
mod delivery;
mod managed;
mod trust;
mod waits;
use super::*;

// These cases install their own fake executor, so build the writable registry without the
// production one that the composition root now installs (rt-wire).
fn registry(root: &Path) -> MethodRegistry {
    crate::server::SKIP_EXECUTION_INSTALL.with(|skip| skip.set(true));
    let registry = super::registry(root);
    crate::server::SKIP_EXECUTION_INSTALL.with(|skip| skip.set(false));
    registry
}
fn cursor_row(root: &Path) -> Value {
    let mut row = retained(root);
    row["provider"] = "cursor".into();
    row
}

use bytes::Bytes;
use nix::sys::signal::Signal;
use tokio::time::{sleep, timeout};

const READY: &str = "\x1b[2J\x1b[H→ ";
const WORK: &str = "\x1b[2J\x1b[H→ Add a follow-up  ctrl+c to stop";
const IDLE: &str = "\x1b[2J\x1b[Hanswer\r\n→ ";

#[derive(Default)]
pub(super) struct Terminal {
    sink: Mutex<Option<Sink>>,
    frame: Mutex<Bytes>,
    writes: Mutex<Vec<Bytes>>,
    signals: Mutex<Vec<Option<Signal>>>,
}
impl Terminal {
    // Process::emit updates the transport replay before calling the registry.
    pub(super) fn pending_output(&self, frame: &'static str) -> impl FnOnce() {
        let bytes = Bytes::from_static(frame.as_bytes());
        *self.frame.lock() = bytes.clone();
        let sink = self.sink.lock().clone().unwrap();
        move || sink(RuntimeEvent::Output(bytes))
    }
    pub(super) fn emit(&self, frame: &'static str) {
        self.pending_output(frame)();
    }
    fn exit(&self) {
        let sink = self.sink.lock().clone().unwrap();
        sink(RuntimeEvent::Exit(ProcessExit {
            exit_code: 0,
            signal: None,
        }));
    }
}
impl ProviderSessionTerminal for Terminal {
    fn snapshot(&self) -> Bytes {
        self.frame.lock().clone()
    }
    fn write(&self, data: Bytes) -> Result<()> {
        self.writes.lock().push(data);
        Ok(())
    }
}
impl SessionRuntime for Terminal {
    fn pid(&self) -> u32 {
        i32::MAX as u32
    }
    fn kill(&self, signal: Option<Signal>) -> Result<()> {
        self.signals.lock().push(signal);
        Ok(())
    }
    fn resize(&self, _: u16, _: u16) -> Result<()> {
        Ok(())
    }
    fn subscribe(&self, sink: Sink) -> (Bytes, Subscription) {
        *self.sink.lock() = Some(sink);
        (self.snapshot(), Subscription::new(|| {}))
    }
}
struct Launch(Arc<Terminal>);
impl Executor for Launch {
    fn start<'a>(
        &'a self,
        record: &'a mut Value,
        _: ProviderLaunchSpec,
        _: usize,
        activate: Activation<'a>,
    ) -> Task<'a, RuntimeHandle> {
        Box::pin(async move {
            activate
                .run(record, || async { Ok(self.0.clone() as RuntimeHandle) })
                .await
        })
    }
}
struct Cursor(Arc<Terminal>);
impl ProviderSessionAdapter for Cursor {
    fn id(&self) -> &str {
        "cursor"
    }
    fn build_launch_spec(&self, record: &Value, _: Option<&str>) -> Result<LaunchPlan> {
        Fake.build_launch_spec(record, None)
    }
    fn build_resume_spec(&self, record: &Value) -> Result<LaunchPlan> {
        self.build_launch_spec(record, None)
    }
    fn initialize_session<'a>(
        &'a self,
        _: &'a Value,
        _: &'a dyn ProviderSessionTerminal,
    ) -> Task<'a> {
        Box::pin(async move {
            self.0.emit(READY);
            self.0.emit(WORK);
            self.0.emit(IDLE);
            sleep(Duration::from_millis(350)).await;
            Ok(())
        })
    }
}
async fn until(mut condition: impl FnMut() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !condition() {
            sleep(Duration::from_millis(5)).await
        }
    })
    .await
    .unwrap()
}
async fn park(
    work: impl FnOnce(Box<dyn FnOnce() + Send>) + Send + 'static,
) -> std::sync::mpsc::Sender<()> {
    let (release, wait) = std::sync::mpsc::channel();
    let (held, start) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        work(Box::new(move || {
            held.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(15));
        }))
    });
    start.await.unwrap();
    release
}

#[tokio::test]
async fn terminal_gap_blocks_retirement_and_resume_until_exact_screen_is_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let row = retained(dir.path());
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    let old = Arc::new(Terminal::default());
    let new = Arc::new(Terminal::default());
    assert!(core.install_executor(Arc::new(Launch(new.clone()))));
    let epoch = core.registry().adopt(id, old.clone()).unwrap();
    let binding = dir
        .path()
        .join(format!("threads/claude-conversations/{id}.json"));
    fs::create_dir_all(binding.parent().unwrap()).unwrap();
    fs::write(&binding, b"{").unwrap();
    old.emit("exact old answer");
    {
        let mut r = session.lock();
        r.inputs.remember(InstructionTurnTarget {
            instruction_id: Uuid::new_v4().to_string(),
            expected_turn: 1,
            rendered_at: now(),
        });
        r.readiness.starting = false;
        r.activity = ProviderTerminalActivity::AwaitingInput;
        r.gate.observed_working = true;
        core.output(&mut r);
        assert_eq!(r.gate.deferred, 1);
    }
    old.exit();
    exited(core.registry(), id).await;
    assert_eq!(core.ledger(id).unwrap()["completedTurns"], 0);
    assert_eq!(session.lock().reservation_floor, 1);
    *old.frame.lock() = Bytes::from_static(b"later redraw");
    assert!(core.resume(id).await.is_err());
    assert_eq!(session.lock().epoch, epoch);
    assert!(new.sink.lock().is_none());
    assert_eq!(core.ledger(id).unwrap()["completedTurns"], 0);
    fs::remove_file(binding).unwrap(); // missing permits fallback on the last read
    core.resume(id).await.unwrap();
    let ledger = core.ledger(id).unwrap();
    assert_eq!(ledger["completedTurns"], 1);
    assert_eq!(ledger["turns"][0]["text"], "exact old answer");
    assert_eq!(session.lock().epoch, epoch + 1);
    new.exit();
    exited(core.registry(), id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn frozen_turn_excludes_a_pending_transport_redraw() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let row = cursor_row(dir.path());
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    let handle = Arc::new(Terminal::default());
    let epoch = core.registry().adopt(id, handle.clone()).unwrap();
    handle.emit(READY);
    handle.emit(WORK);
    handle.emit(IDLE);
    assert_eq!(session.lock().gate.deferred, 1);

    // Freeze the idle revision while the next repaint is waiting to publish.
    let publish =
        handle.pending_output("\x1b[2J\x1b[Hnext answer\r\n→ Add a follow-up  ctrl+c to stop");
    core.freeze_turns(&mut session.lock());
    publish();
    handle.emit("\x1b[2J\x1b[Hnext answer\r\n→ ");
    core.freeze_turns(&mut session.lock());
    assert_eq!(session.lock().gate.deferred, 2);

    core.stage(Stage::Reconcile, session, epoch).await.unwrap();
    let ledger = core.ledger(id).unwrap();
    assert_eq!(ledger["completedTurns"], 2);
    assert_eq!(ledger["turns"][0]["text"], "answer\n→");
    assert_eq!(ledger["turns"][1]["text"], "next answer\n→");
    core.registry().remove(id);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn delayed_receipt_does_not_consume_the_next_working_frame() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let mut row = retained(dir.path());
    row["provider"] = "cursor".into();
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    let handle = Arc::new(Terminal::default());
    let epoch = core.registry().adopt(id, handle.clone()).unwrap();
    handle.emit(READY);
    handle.emit(WORK);
    assert_eq!(session.lock().activity, ProviderTerminalActivity::Working);
    handle.emit(IDLE);
    until(|| !session.lock().gate.observed_working).await;
    let owner = core.clone();
    let release = park(move |block| {
        owner
            .writers
            .evidence
            .deletion_authority(|| {
                block();
                Ok(())
            })
            .unwrap()
    })
    .await;
    let owner = core.clone();
    let live = session.clone();
    let capture = tokio::spawn(async move { owner.stage(Stage::Reconcile, live, epoch).await });
    until(|| session.lock().gate.commit_poisoned == Some(false)).await;
    handle.emit(WORK);
    release.send(()).unwrap();
    capture.await.unwrap().unwrap();
    assert_eq!(session.lock().completed_turns, 1);
    assert!(session.lock().gate.observed_working);
    handle.emit("\x1b[2J\x1b[Hsecond answer\r\n→ ");
    until(|| !session.lock().gate.observed_working).await;
    core.stage(Stage::Reconcile, session.clone(), epoch)
        .await
        .unwrap();
    let ledger = core.ledger(id).unwrap();
    assert_eq!(ledger["completedTurns"], 2);
    assert!(text(&ledger["turns"][1]["text"]).contains("second answer"));
    handle.exit();
    exited(core.registry(), id).await;
    core.shutdown().await.unwrap();
}

fn fake_cursor(core: &SessionCore) -> Arc<Terminal> {
    let handle = Arc::new(Terminal::default());
    core.registry()
        .register_adapter(Arc::new(Cursor(handle.clone())));
    assert!(core.install_executor(Arc::new(Launch(handle.clone()))));
    handle
}

#[tokio::test]
async fn setup_cycle_before_second_enter_does_not_complete_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let handle = fake_cursor(&core);
    let mut params = request(dir.path());
    params["provider"] = "cursor".into();
    let row = rpc_call(&reg, "session.start", &params).await.unwrap();
    let id = text(&row["id"]);
    let session = core.registry().session(id).unwrap();
    let epoch = session.lock().epoch;
    assert!(session.lock().readiness.observed_cursor_work);
    assert!(!session.lock().readiness.pending());
    core.stage(Stage::Reconcile, session.clone(), epoch)
        .await
        .unwrap();
    assert_eq!(core.ledger(id).unwrap()["completedTurns"], 0);
    handle.exit();
    exited(core.registry(), id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn replacement_cycle_while_resume_event_is_blocked_is_observed() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let handle = fake_cursor(&core);
    let mut row = retained(dir.path());
    row["provider"] = "cursor".into();
    row["executionState"] = "exited".into();
    row["exitCode"] = 0.into();
    let id = text(&row["id"]).to_owned();
    let session = core.registry().insert(row, false).unwrap();
    let owner = core.clone();
    let release = park(move |block| {
        let _guard = owner.events.lock();
        block()
    })
    .await;
    let owner = core.clone();
    let key = id.clone();
    let resume = tokio::spawn(async move { owner.resume(&key).await });
    until(|| session.lock().epoch == 1).await;
    assert!(session.lock().resuming);
    handle.emit(READY);
    handle.emit(WORK);
    handle.emit(IDLE);
    sleep(Duration::from_millis(350)).await;
    let reserved = session.lock().gate.deferred;
    release.send(()).unwrap();
    resume.await.unwrap().unwrap();
    assert_eq!(reserved, 1);
    until(|| session.lock().completed_turns == 1).await;
    assert!(text(&core.ledger(&id).unwrap()["turns"][0]["text"]).contains("answer"));
    handle.exit();
    exited(core.registry(), &id).await;
    core.shutdown().await.unwrap();
}

fn oracle() -> Value {
    jsjson::parse(include_str!(
        "../../../../../tests/oracles/fix-core/expected.json"
    ))
    .unwrap()
}
#[tokio::test]
async fn invalid_selected_profile_precedes_workspace_verification() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("config.json"),
        jsjson::stringify(&json!({"workerExecution":{"hostProfile":"Bad Profile"}})).unwrap(),
    )
    .unwrap();
    let reg = registry(dir.path());
    let mut params = request(&dir.path().join("missing"));
    for case in ["mismatch", "badProfile"] {
        if case == "mismatch" {
            params["executionProfile"] = "other".into()
        } else {
            remove(&mut params, "executionProfile")
        }
        let e = rpc_call(&reg, "session.start", &params).await.unwrap_err();
        assert_eq!(
            json!({"code":e.code,"message":e.message}),
            oracle()["errors"][case]
        );
    }
    assert!(reg.runtime().unwrap().list().is_empty());
}

#[tokio::test]
async fn native_receipt_and_new_work_in_one_sample_keep_the_new_turn_working() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let row = retained(dir.path());
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    let project = dir
        .path()
        .join("projects")
        .join(store::transcript_lines::claude_project_slug(text(
            &row["cwd"],
        )));
    fs::create_dir_all(&project).unwrap();
    let frames = [
        json!({"type":"assistant","timestamp":now(),"message":{"id":"msg_done",
            "role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"first"}]}}),
        json!({"type":"system","subtype":"turn_duration","timestamp":now()}),
        json!({"type":"user","uuid":"second","timestamp":now(),
            "message":{"role":"user","content":"start second turn"}}),
    ];
    let body = frames
        .map(|frame| jsjson::stringify(&frame).unwrap())
        .join("\n")
        + "\n";
    fs::write(project.join(format!("{id}.jsonl")), body).unwrap();
    core.stage(Stage::Reconcile, session.clone(), 0)
        .await
        .unwrap();
    let r = session.lock();
    assert_eq!(r.completed_turns, 1);
    assert_eq!(r.native_activity, Some(ProviderTerminalActivity::Working));
    assert!(r.gate.observed_working);
    assert!(!r.native_turn_settled);
}
