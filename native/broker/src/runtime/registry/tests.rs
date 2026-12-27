mod assembly;
mod lifecycle;
use super::super::assembly::SessionRuntimeAssembly;
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

const ID: &str = "worker";
const IDLE: &str = "\x1b[2J\x1b[H› Ask Codex to do anything\n? for shortcuts";
const MODAL: &str = "\x1b[2J\x1b[HWould you like to run the following command?\n› 1. Yes, proceed";

#[derive(Default)]
struct Fake {
    writes: Mutex<Vec<Bytes>>,
    sink: Mutex<Option<Sink>>,
    snapshot: Mutex<Bytes>,
}
impl Fake {
    fn emit(&self, text: &str) {
        self.snapshot
            .lock()
            .clone_from(&Bytes::copy_from_slice(text.as_bytes()));
        let sink = self.sink.lock().clone().unwrap();
        sink(RuntimeEvent::Output(Bytes::copy_from_slice(
            text.as_bytes(),
        )))
    }
    fn exit(&self, code: i32) {
        let sink = self.sink.lock().clone().unwrap();
        sink(RuntimeEvent::Exit(ProcessExit {
            exit_code: code,
            signal: None,
        }))
    }
}
impl ProviderSessionTerminal for Fake {
    fn snapshot(&self) -> Bytes {
        self.snapshot.lock().clone()
    }
    fn write(&self, data: Bytes) -> Result<()> {
        self.writes.lock().push(data);
        Ok(())
    }
}
impl SessionRuntime for Fake {
    fn pid(&self) -> u32 {
        42
    }
    fn kill(&self, _: Option<nix::sys::signal::Signal>) -> Result<()> {
        Ok(())
    }
    fn resize(&self, _: u16, _: u16) -> Result<()> {
        Ok(())
    }
    fn subscribe(&self, sink: Sink) -> (Bytes, Subscription) {
        *self.sink.lock() = Some(sink);
        // Keep stale sinks callable even after the guard is dropped, to exercise generation fencing.
        (self.snapshot(), Subscription::new(|| {}))
    }
}
#[derive(Default)]
struct AdapterFake {
    cleanup: AtomicBool,
    provider: Option<&'static str>,
}
impl ProviderSessionAdapter for AdapterFake {
    fn id(&self) -> &str {
        self.provider.unwrap_or("codex")
    }
    fn build_launch_spec(&self, _: &Value, _: Option<&str>) -> Result<LaunchPlan> {
        Ok(LaunchPlan::default())
    }
    fn build_resume_spec(&self, _: &Value) -> Result<LaunchPlan> {
        Ok(LaunchPlan::default())
    }
    fn cleanup_launch<'a>(&'a self, _: &'a Value) -> Task<'a> {
        self.cleanup.store(true, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}
#[derive(Default)]
struct Effects {
    log: Mutex<Vec<Effect>>,
    wait: Mutex<Option<Stage>>,
    hold_attach: AtomicBool,
    started: Notify,
    go: Notify,
    fail: AtomicBool,
}
impl SessionEffects for Effects {
    fn apply(&self, effect: Effect) -> Task<'_> {
        let attaching = matches!(&effect, Effect::Event(e) if e["type"] == "session.attached");
        self.log.lock().push(effect);
        Box::pin(async move {
            if attaching && self.hold_attach.load(Ordering::SeqCst) {
                self.go.notified().await;
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err(RegistryError::new("FAKE", "append failed"));
            }
            Ok(())
        })
    }
    fn stage(&self, stage: Stage, _: LiveSession, _: u64) -> Task<'_, bool> {
        Box::pin(async move {
            let block = *self.wait.lock() == Some(stage);
            if block {
                self.started.notify_one();
                self.go.notified().await
            }
            Ok(true)
        })
    }
    fn modal(&self, r: &RuntimeSession) -> Option<Value> {
        r.replay
            .input_frame_text()
            .contains("Yes, proceed")
            .then(|| {
                json!({
                    "kind":"permission-approval","fingerprint":"question",
                    "provider":"codex","answers":[{"id":"approve"},{"id":"raw"}]
                })
            })
    }
}
fn record() -> Value {
    json!({
        "id":ID,"kind":"worker","provider":"codex","pid":42,"exitCode":null,
        "executionState":"active","attachmentState":"detached","childIds":[],
        "updatedAt":"2026-01-01T00:00:00.000Z"
    })
}
fn fixture() -> (RegistryHandle, Arc<Fake>, Arc<Effects>) {
    let effects = Arc::new(Effects::default());
    let reg = LiveRegistry::new(effects.clone(), 131072, 300);
    reg.register_adapter(Arc::new(AdapterFake::default()));
    reg.insert(record(), true).unwrap();
    let p = Arc::new(Fake::default());
    reg.adopt(ID, p.clone()).unwrap();
    (reg, p, effects)
}
fn sink() -> Sink {
    Arc::new(|_| {})
}
fn instruction() -> Instruction {
    let mut i = Instruction::new("Standby.");
    i.instruction_id = Some("i".into());
    i
}

fn output_sink() -> (Sink, Arc<Mutex<Vec<Bytes>>>) {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let out = frames.clone();
    let sink = Arc::new(move |event| {
        let RuntimeEvent::Output(bytes) = event else {
            panic!("unexpected {event:?}")
        };
        out.lock().push(bytes);
    });
    (sink, frames)
}

#[tokio::test]
async fn attach_replay_does_not_duplicate_a_pending_transport_callback() {
    let (reg, p, _) = fixture();
    let banner = Bytes::from_static(b"Fixture ready\r\n");
    // Process::emit updates the transport replay before invoking the registry.
    // Pause between those two operations until both clients have attached.
    *p.snapshot.lock() = banner.clone();
    let pending = p.sink.lock().clone().unwrap();
    let mut clients = vec![];
    for (id, mode) in [("a", AttachmentMode::Control), ("b", AttachmentMode::Watch)] {
        let (sink, frames) = output_sink();
        let replay = reg.attach(ID, id, mode, sink).await.unwrap();
        clients.push((replay, frames));
    }
    pending(RuntimeEvent::Output(banner.clone()));
    p.emit("hello");
    for (replay, frames) in clients {
        let mut bytes = replay.to_vec();
        for frame in frames.lock().iter() {
            bytes.extend_from_slice(frame);
        }
        assert_eq!(Bytes::from(bytes), "Fixture ready\r\nhello");
        assert_eq!(
            frames.lock().as_slice(),
            &[banner.clone(), Bytes::from_static(b"hello")]
        );
    }
}

#[tokio::test]
async fn attach_replay_excludes_live_bytes_during_event_persistence() {
    let (reg, old, effects) = fixture();
    old.emit("previous generation");
    let p = Arc::new(Fake::default());
    *p.snapshot.lock() = Bytes::from_static(b"hello");
    reg.adopt(ID, p.clone()).unwrap();
    effects.hold_attach.store(true, Ordering::SeqCst);
    let (sink, frames) = output_sink();
    let watch = reg.attach(ID, "c", AttachmentMode::Watch, sink);
    tokio::pin!(watch);
    assert!(futures::poll!(&mut watch).is_pending());
    // A genuine repeat of the same bytes must still be delivered live.
    *p.snapshot.lock() = Bytes::from_static(b"hellohello");
    p.sink.lock().clone().unwrap()(RuntimeEvent::Output(Bytes::from_static(b"hello")));
    effects.go.notify_one();
    assert_eq!(watch.await.unwrap(), "hello");
    assert_eq!(frames.lock().as_slice(), &["hello"]);
    assert_eq!(reg.snapshot(ID).unwrap(), "hellohello");
}

#[tokio::test]
async fn controller_watchers_rollback_and_raw_focus() {
    let (reg, p, effects) = fixture();
    effects.fail.store(true, Ordering::SeqCst);
    assert!(
        reg.attach(ID, "a", AttachmentMode::Control, sink())
            .await
            .is_err()
    );
    assert_eq!(reg.get(ID).unwrap()["attachmentState"], "detached");
    effects.fail.store(false, Ordering::SeqCst);
    let output = Arc::new(Mutex::new(Vec::new()));
    let events = output.clone();
    reg.attach(
        ID,
        "watch",
        AttachmentMode::Watch,
        Arc::new(move |event| events.lock().push(event)),
    )
    .await
    .unwrap();
    reg.attach(ID, "a", AttachmentMode::Control, sink())
        .await
        .unwrap();
    assert_eq!(
        reg.attach(ID, "b", AttachmentMode::Control, sink())
            .await
            .unwrap_err()
            .code,
        "SESSION_ALREADY_CONTROLLED"
    );
    assert_eq!(
        reg.resize(ID, Some("watch"), 40, 25).unwrap_err().code,
        "NOT_SESSION_CONTROLLER"
    );
    let session = reg.session(ID).unwrap();
    let revision = session.lock().revision;
    reg.write(ID, Some("a"), Bytes::from_static(b"\x1b[I"))
        .await
        .unwrap();
    assert_eq!(session.lock().revision, revision);
    reg.write(ID, Some("a"), Bytes::from_static(b"\x1b\r"))
        .await
        .unwrap();
    assert_eq!(p.writes.lock()[1].as_ref(), b"\x1b\r");
    assert_eq!(session.lock().revision, revision + 1);
    assert!(
        reg.submit_instruction(ID, instruction())
            .await
            .unwrap_err()
            .instruction_refused
    );
    reg.release_client("a").await.unwrap();
    assert_eq!(reg.get(ID).unwrap()["attachmentState"], "watched");
    p.emit("API Error: 401 authentication_error\n");
    assert_eq!(reg.get(ID).unwrap()["executionState"], "errored");
    assert_eq!(reg.get(ID).unwrap()["attachmentState"], "detached");
    assert!(matches!(
        output.lock().as_slice(),
        [RuntimeEvent::Output(_), RuntimeEvent::Failed(_)]
    ));
}
#[tokio::test]
async fn modal_presses_only_enumerated_current_answer() {
    let (reg, p, _) = fixture();
    assert_eq!(
        reg.submit_instruction(ID, instruction())
            .await
            .unwrap()
            .hold,
        Some("provider-starting")
    );
    p.emit(MODAL);
    assert_eq!(
        reg.submit_instruction(ID, instruction())
            .await
            .unwrap()
            .hold,
        Some("provider-modal")
    );
    assert_eq!(
        reg.answer_modal(ID, "stale", "approve").await.unwrap()["status"],
        "fingerprint-mismatch"
    );
    assert_eq!(
        reg.answer_modal(ID, "question", "raw").await.unwrap()["status"],
        "unsupported-answer"
    );
    assert!(p.writes.lock().is_empty());
    assert_eq!(
        reg.answer_modal(ID, "question", "approve").await.unwrap()["status"],
        "pressed"
    );
    assert_eq!(p.writes.lock()[0].as_ref(), b"\r");
    p.emit(IDLE);
    assert_eq!(
        reg.answer_modal(ID, "question", "approve").await.unwrap()["status"],
        "no-modal"
    );
}
#[tokio::test]
async fn native_preflight_rechecks_controller_and_revision() {
    let (reg, p, effects) = fixture();
    p.emit(IDLE);
    *effects.wait.lock() = Some(Stage::Reconcile);
    for acquire_controller in [true, false] {
        let r = reg.clone();
        let pending = tokio::spawn(async move { r.submit_instruction(ID, instruction()).await });
        timeout(Duration::from_secs(8), effects.started.notified())
            .await
            .unwrap();
        assert_eq!(
            reg.submit_instruction(ID, instruction())
                .await
                .unwrap()
                .hold,
            Some("admission-in-progress")
        );
        if acquire_controller {
            reg.attach(ID, "a", AttachmentMode::Control, sink())
                .await
                .unwrap();
        } else {
            p.emit(IDLE)
        }
        effects.go.notify_one();
        let result = pending.await.unwrap();
        if acquire_controller {
            assert!(result.unwrap_err().instruction_refused);
            reg.detach(ID, "a").await.unwrap();
        } else {
            assert_eq!(result.unwrap().hold, Some("observation-changed"))
        }
    }
    assert!(p.writes.lock().is_empty());
}
#[tokio::test]
async fn finalization_fences_and_stale_callbacks() {
    let (reg, p, effects) = fixture();
    *effects.wait.lock() = Some(Stage::Terminal(ProcessExit {
        exit_code: 1,
        signal: None,
    }));
    p.exit(1);
    assert_eq!(
        reg.write(ID, None, Bytes::new()).await.unwrap_err().message,
        "Session is finalizing its last durable turn"
    );
    timeout(Duration::from_secs(8), effects.started.notified())
        .await
        .unwrap();
    let next = Arc::new(Fake::default());
    reg.adopt(ID, next.clone()).unwrap();
    next.emit(IDLE);
    p.emit("API Error: 403 permission_error");
    p.exit(1);
    effects.go.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(reg.get(ID).unwrap()["executionState"], "active");
    reg.submit(ID, None, "hello").await.unwrap();
    assert_eq!(next.writes.lock()[0], "\x1b[200~hello\x1b[201~\x1b[13u");
    next.exit(0);
    timeout(Duration::from_secs(8), async {
        while reg.runtime_presence(ID).unwrap() != "absent" {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    assert_eq!(reg.get(ID).unwrap()["executionState"], "exited");
}
#[tokio::test]
async fn rendered_is_not_a_receipt_and_retries_only_repress_enter() {
    let (reg, p, effects) = fixture();
    p.emit(IDLE);
    let result = reg.submit_instruction(ID, instruction()).await.unwrap();
    assert_eq!((result.state, result.expected_turn), ("rendered", Some(1)));
    assert_eq!(p.writes.lock()[0], "\x1b[200~Standby.\x1b[201~\x1b[13u");
    assert_eq!(
        reg.submit_instruction(ID, instruction())
            .await
            .unwrap()
            .hold,
        Some("input-consumption-pending")
    );
    p.emit("\x1b[2J\x1b[H› Standby.\ntab to queue message");
    timeout(Duration::from_secs(24), async {
        let unsent = |e: &Effect| {
            matches!(e, Effect::Transcript(v) if v["text"].as_str().unwrap_or("").starts_with("instruction still unsent"))
        };
        while !effects.log.lock().iter().any(unsent) {
            sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    let writes = p.writes.lock().clone();
    assert_eq!(writes.len(), 3);
    assert!(writes[1..].iter().all(|v| v == "\x1b[13u"));
    p.emit("\x1b[2J\x1b[H• Working (0s • esc to interrupt)");
    let session = reg.session(ID).unwrap();
    let epoch = session.lock().epoch;
    assert_eq!(session.lock().inputs.rendered[0].state, "acknowledged");
    reg.record_completion(ID, epoch, 1, true, false).unwrap();
    assert!(session.lock().inputs.rendered.is_empty());
}
#[tokio::test]
async fn wake_waits_for_operator_and_human_reservations() {
    let (reg, p, _) = fixture();
    p.emit(IDLE);
    let s = reg.session(ID).unwrap();
    s.lock().record["kind"] = "orchestrator".into();
    let mut wake = instruction();
    wake.source = "broker";
    wake.metadata = json!({"actorSessionId":ID,"brokerOwned":true,"submissionKind":"wake"});
    reg.attach(ID, "client", AttachmentMode::Control, sink())
        .await
        .unwrap();
    assert_eq!(
        reg.submit_instruction(ID, wake.clone())
            .await
            .unwrap_err()
            .message,
        "wake-operator-active"
    );
    s.lock().last_operator = Instant::now() - Duration::from_secs(4);
    s.lock().human_submissions = 1;
    assert_eq!(
        reg.submit_instruction(ID, wake.clone())
            .await
            .unwrap_err()
            .message,
        "wake-turn-in-flight"
    );
    s.lock().human_submissions = 0;
    p.emit("\x1b[2J\x1b[H› operator text\ntab to queue");
    assert_eq!(
        reg.submit_instruction(ID, wake.clone())
            .await
            .unwrap_err()
            .message,
        "wake-composer-occupied"
    );
    p.emit(IDLE);
    assert_eq!(
        reg.submit_instruction(ID, wake).await.unwrap().state,
        "rendered"
    );
}
#[tokio::test]
async fn recovery_has_no_handle_or_argv_resend() {
    let reg = LiveRegistry::new(Arc::new(Effects::default()), 32, 3);
    let mut stored = record();
    stored["initialInstructionId"] = "first".into();
    let assembly = SessionRuntimeAssembly::host(reg.clone());
    assembly.recover([stored]).await.unwrap();
    assert_eq!(reg.runtime_presence(ID).unwrap(), "absent");
    assert!(!reg.owns_process(ID).unwrap());
    assert_eq!(reg.get(ID).unwrap()["attentionState"], "interrupted");
    let s = reg.session(ID).unwrap();
    assert!(s.lock().inputs.rendered[0].message_head.is_none());
    assert!(s.lock().inputs.snapshot().is_empty());
}
#[tokio::test]
async fn frame_bus_coalesces_but_material_update_cancels_pending() {
    let bus = SessionUpdateBus::default();
    let received = Arc::new(Mutex::new(vec![]));
    let out = received.clone();
    let sub = bus.subscribe(move |e| out.lock().push(e.clone()));
    for _ in 0..100 {
        bus.schedule("a");
        bus.schedule("b")
    }
    bus.notify(SessionUpdate::Session("b".into()));
    assert_eq!(*received.lock(), [SessionUpdate::Session("b".into())]);
    sleep(Duration::from_millis(100)).await;
    drop(sub);
    bus.notify(SessionUpdate::Session("c".into()));
    assert_eq!(received.lock().len(), 2);
}
