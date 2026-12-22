use super::*;

#[tokio::test]
async fn unavailable_terminal_evidence_blocks_replacement_until_exact_screen_drains() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let replacement = fake_cursor(&core);
    let row = retained(root);
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    let old = Arc::new(Terminal::default());
    core.registry().adopt(id, old.clone()).unwrap();
    core.registry().finish_initialization(id, false).unwrap();
    let bad = root.join(format!("threads/claude-conversations/{id}.json"));
    fs::create_dir_all(&bad).unwrap();
    let request = CaptureWorkerTurns {
        session_id: id.into(),
        provider: "claude".into(),
        cwd: root.to_str().unwrap().into(),
        turn_number: 1,
        allow_fallback: Some(true),
        ..Default::default()
    };
    assert_eq!(
        core.sample(&request)
            .unwrap()
            .observation
            .native_source_status
            .as_deref(),
        Some("source-error")
    );
    {
        let mut r = session.lock();
        let target = InstructionTurnTarget {
            instruction_id: Uuid::new_v4().to_string(),
            expected_turn: 1,
            rendered_at: now(),
        };
        r.inputs.remember(target.clone());
        r.inputs
            .rendered
            .push(crate::runtime::input::RenderedInstruction::restored(target));
        *old.frame.lock() = Bytes::from_static(b"frozen outgoing answer");
        r.readiness.starting = false;
        r.gate.observed_working = true;
        r.activity = ProviderTerminalActivity::AwaitingInput;
        core.output(&mut r);
        assert_eq!(r.gate.deferred, 1);
    }
    old.exit();
    exited(core.registry(), id).await;
    assert_eq!(session.lock().completed_turns, 0);
    assert_eq!(session.lock().reservation_floor, 1);
    assert_eq!(session.lock().inputs.rendered.len(), 1);
    *old.frame.lock() = Bytes::from_static(b"unrelated redraw");
    for _ in 0..2 {
        assert!(core.resume(id).await.is_err());
        assert_eq!(core.get(id).unwrap()["generation"], 1);
        assert_eq!(core.ledger(id).unwrap()["completedTurns"], 0);
        assert!(replacement.sink.lock().is_none());
    }
    fs::remove_dir(&bad).unwrap();
    assert_eq!(core.resume(id).await.unwrap()["generation"], 2);
    let ledger = core.ledger(id).unwrap();
    assert_eq!(ledger["completedTurns"], 1);
    assert_eq!(ledger["turns"][0]["text"], "frozen outgoing answer");
    assert!(session.lock().inputs.rendered.is_empty());
    replacement.exit();
    exited(core.registry(), id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_error_does_not_cancel_pending_sibling_stop() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let a = cursor_row(dir.path());
    let b = cursor_row(dir.path());
    let mut parent = cursor_row(dir.path());
    let id = text(&parent["id"]).to_owned();
    parent["childIds"] = json!([a["id"], b["id"]]);
    parent["exitCode"] = 0.into();
    parent["executionState"] = "cancelled".into();
    parent["attentionState"] = "stopped".into();
    core.registry().insert(parent, false).unwrap();
    let child = core.registry().insert(a, false).unwrap();
    let handle = Arc::new(Terminal::default());
    child.lock().handle = Some(handle.clone());
    // The second active child lost its runtime. Bypass external lifecycle
    // hooks and hold the healthy child at the catalog put.
    core.registry().insert(b, false).unwrap();
    core.closing.store(true, Ordering::Release);
    let owner = core.clone();
    let release = park(move |wait| {
        let _lock = owner.writers.catalog.lock();
        wait()
    })
    .await;
    let owner = core.clone();
    let task = tokio::spawn(async move { owner.stop_tree(&id).await });
    until(|| child.lock().stop_requested).await;
    assert!(handle.signals.lock().is_empty());
    let error = timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, "SESSION_NOT_ACTIVE");
    release.send(()).unwrap();
    until(|| !handle.signals.lock().is_empty()).await;
    assert_eq!(*handle.signals.lock(), [Some(Signal::SIGTERM)]);
    core.drain_updates().await;
}

async fn enqueue(core: &SessionCore, id: &str, message: &str) -> Value {
    let feed = core.feed().unwrap().clone();
    let input = json!({"actorSessionId":id,"targetSessionId":id,"message":message,"messageId":Uuid::new_v4().to_string()});
    writers::spawn(move || feed.enqueue_broker(&input))
        .await
        .unwrap()
        .unwrap()
}

fn claude_answer(root: &Path, id: &str, n: u64) {
    use std::io::Write;
    let project = root
        .join("projects")
        .join(store::transcript_lines::claude_project_slug(
            root.to_str().unwrap(),
        ));
    fs::create_dir_all(&project).unwrap();
    let mut transcript = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(project.join(format!("{id}.jsonl")))
        .unwrap();
    for frame in [
        json!({"type":"assistant","timestamp":now(),"message":{"id":format!("msg_{n}"),
            "role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":format!("answer {n}")}]}}),
        json!({"type":"system","subtype":"turn_duration","timestamp":now()}),
    ] {
        writeln!(transcript, "{frame}").unwrap();
    }
}

const CLAUDE_TRUST: &str = "\x1b[2J\x1b[HQuick safety check: Is this a project you created or one you trust?\r\n❯ No, exit\r\n  Yes, I trust this folder\r\nEnter to confirm · Esc to cancel";
const CLAUDE_READY: &str =
    "\x1b[2J\x1b[Hanswer\r\n──────────\r\n❯ \r\n──────────\r\n⏵⏵ auto mode on (shift+tab to cycle)";

#[tokio::test]
async fn claude_post_turn_receipt_waits_for_current_prompt_and_releases_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let live = core.registry();
    let process = Arc::new(Terminal::default());
    let mut row = retained(root);
    row["kind"] = "orchestrator".into();
    row["initialInstructionId"] = Uuid::new_v4().to_string().into();
    let id = text(&row["id"]);
    let session = live.insert(row.clone(), true).unwrap();
    let epoch = live.adopt(id, process.clone()).unwrap();
    live.finish_initialization(id, true).unwrap();
    live.persist(&session).await.unwrap();
    process.emit(CLAUDE_TRUST);
    assert_eq!(core.worker_truth(id).unwrap()["state"], "blocked-modal");
    // Resolution and a real first response precede the end of a synchronized repaint.
    process.emit("\x1b[?2026h\x1b[2J\x1b[Hanswer 1\r\n❯ \r\n? for shortcuts");
    session.lock().readiness.started_at = tokio::time::Instant::now() - Duration::from_secs(90);
    assert_eq!(core.worker_truth(id).unwrap()["state"], "stalled");
    claude_answer(root, id, 1);
    core.stage(Stage::Reconcile, session.clone(), epoch)
        .await
        .unwrap();
    let truth = core.worker_truth(id).unwrap();
    assert_eq!(truth["canonicalTurns"], 1, "{truth}");
    assert_eq!(truth["pendingInstructions"], 0);
    assert_eq!(truth["state"], "unknown", "{truth}");
    assert_eq!(truth["inputReadiness"], "unconfirmed");
    assert_eq!(truth["lastConfirmed"]["state"], "stalled");
    assert!(text(&truth["detail"]).contains("redraw"), "{truth}");
    assert!(truth.get("stallKind").is_none());
    assert!(!live.ready_for_instruction(id).await.unwrap());
    let wait = core
        .wait_for_worker_results(&[(id.into(), 1)], Duration::ZERO, 1000)
        .await
        .unwrap();
    let result = &wait["results"][0];
    assert_eq!(result["status"], "completed", "{wait}");
    assert_eq!(result["text"], "answer 1");
    assert_eq!(result["provenance"], "provider-transcript");

    let sent = enqueue(&core, id, "follow up").await;
    let instruction = text(&sent["id"]);
    let current = || {
        store::InstructionStore::new(root)
            .get(instruction)
            .unwrap()
            .unwrap()
    };
    until(|| current()["status"] == "queued").await;
    assert_eq!(current()["holdReason"], "provider-starting");
    assert!(text(&current()["holdDetail"]).contains("redraw"));
    assert_eq!(
        core.worker_truth(id).unwrap()["inputReadiness"],
        "delivery-held"
    );
    assert!(process.writes.lock().is_empty());
    // A generation-guarded unattended reply must not bypass the same hold.
    let reply = live.submit_guarded(id, None, "guarded", row["generation"].as_u64().unwrap());
    assert!(timeout(Duration::from_millis(50), reply).await.is_err());
    assert!(process.writes.lock().is_empty());
    process.emit("\x1b[?2026l");
    until(|| current()["status"] == "rendered").await;
    assert_eq!(current()["expectedTurn"], 2);
    assert_eq!(
        process.writes.lock().as_slice(),
        &[Bytes::from_static(b"follow up\x1b[13u")]
    );
    process.emit(CLAUDE_READY);
    claude_answer(root, id, 2);
    core.stage(Stage::Reconcile, session.clone(), epoch)
        .await
        .unwrap();
    until(|| current()["status"] == "completed").await;
    let ledger = core.ledger(id).unwrap();
    assert_eq!(ledger["canonicalTurns"], 2);
    assert_eq!(ledger["turns"][1]["text"], "answer 2");
    // Native receipts are joined to the instruction by their durable ordinal.
    let target = ledger["instructionTargets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|target| target["instructionId"] == instruction)
        .unwrap();
    assert_eq!(
        target["expectedTurn"],
        ledger["turns"][1]["data"]["turnNumber"]
    );
    assert_eq!(target["expectedTurn"], 2);
    assert_eq!(target["renderedAt"], current()["renderedAt"]);
    assert_eq!(ledger["turns"][1]["data"]["transport"], "provider-native");
    assert_eq!(core.worker_truth(id).unwrap()["state"], "idle");
    assert_eq!(process.writes.lock().len(), 1);
    process.exit();
    exited(live, id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn claude_post_turn_earlier_ready_prompt_cannot_authorize_later_unknown_tail() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let live = core.registry();
    let process = Arc::new(Terminal::default());
    let row = retained(root);
    let id = text(&row["id"]);
    let session = live.insert(row.clone(), false).unwrap();
    let epoch = live.adopt(id, process.clone()).unwrap();
    live.finish_initialization(id, true).unwrap();
    process.emit(CLAUDE_READY);
    process.emit("\x1b[2J\x1b[HWorking… (esc to interrupt)\r\n❯ \r\n? for shortcuts");
    claude_answer(root, id, 1);
    core.stage(Stage::Reconcile, session.clone(), epoch)
        .await
        .unwrap();
    // A native receipt can arrive before Claude removes its busy indicator.
    assert!(!live.ready_for_instruction(id).await.unwrap());
    process.emit(CLAUDE_READY);
    assert!(live.ready_for_instruction(id).await.unwrap());
    for (frame, state) in [
        ("\x1b[?2026", "unknown"),
        ("h\x1b[2J\x1b[H❯ \r\n? for shortcuts", "unknown"),
        ("\x1b[2J\x1b[HSign in to continue\x1b[?2026l", "unknown"),
        (CLAUDE_TRUST, "blocked-modal"),
        (
            "\x1b[2J\x1b[H❯ human draft\r\n? for shortcuts",
            "blocked-composer",
        ),
        (
            "\x1b[2J\x1b[H❯ \r\ntab to queue message",
            "blocked-composer",
        ),
        (
            "\x1b[2J\x1b[H2 queued messages\r\n❯ \r\n? for shortcuts",
            "blocked-composer",
        ),
        ("\x1b[2J\x1b[Hanswer 文\r\n❯ \r\n? for shortcuts", "unknown"),
    ] {
        process.emit(frame);
        assert!(!live.ready_for_instruction(id).await.unwrap(), "{frame:?}");
        let truth = core.worker_truth(id).unwrap();
        assert_eq!(truth["state"], state, "{frame:?} {truth}");
        if state == "unknown" {
            assert_eq!(truth["inputReadiness"], "unconfirmed");
            let detail = text(&truth["detail"]);
            assert!(!detail.contains("Sign in") && !detail.contains("answer"));
        }
        assert!(process.writes.lock().is_empty());
    }
    process.emit(CLAUDE_READY);
    assert!(live.ready_for_instruction(id).await.unwrap());
    // Login and raw human input continue to go through the ordinary controller path.
    process.emit("\x1b[2J\x1b[HSign in to continue");
    live.attach(id, "human", AttachmentMode::Control, Arc::new(|_| {}))
        .await
        .unwrap();
    live.write(id, Some("human"), Bytes::from_static(b"\x1b"))
        .await
        .unwrap();
    assert_eq!(
        process.writes.lock().as_slice(),
        &[Bytes::from_static(b"\x1b")]
    );
    process.exit();
    exited(live, id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn claude_post_turn_older_receipt_cannot_clear_newer_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let live = core.registry();
    let process = Arc::new(Terminal::default());
    let mut row = retained(root);
    row["initialInstructionId"] = Uuid::new_v4().to_string().into();
    let id = text(&row["id"]);
    let session = live.insert(row.clone(), true).unwrap();
    let epoch = live.adopt(id, process.clone()).unwrap();
    live.finish_initialization(id, true).unwrap();
    claude_answer(root, id, 1);
    // Native timestamps use wall-clock milliseconds. This work could be another turn.
    sleep(Duration::from_millis(10)).await;
    process.emit("\x1b[2J\x1b[HWorking… (esc to interrupt)");
    process.emit(CLAUDE_READY);
    core.stage(Stage::Reconcile, session.clone(), epoch)
        .await
        .unwrap();
    let truth = core.worker_truth(id).unwrap();
    assert_eq!(truth["canonicalTurns"], 1);
    assert_eq!(truth["pendingInstructions"], 0);
    assert_eq!(truth["state"], "unknown", "{truth}");
    assert_eq!(truth["inputReadiness"], "unconfirmed");
    assert!(text(&truth["detail"]).contains("work"), "{truth}");
    assert!(!live.ready_for_instruction(id).await.unwrap());
    assert!(process.writes.lock().is_empty());
    process.exit();
    exited(live, id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn acknowledgment_during_put_does_not_strand_the_next_instruction() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let process = fake_cursor(&core);
    let row = cursor_row(root);
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    core.registry().adopt(id, process.clone()).unwrap();
    core.registry().finish_initialization(id, false).unwrap();
    process.emit(READY);
    core.registry().persist(&session).await.unwrap();
    let owner = core.clone();
    let release = park(move |wait| {
        let _lock = owner.writers.catalog.lock();
        wait()
    })
    .await;
    let lookup = |row: &Value| {
        store::InstructionStore::new(root)
            .get(text(&row["id"]))
            .unwrap()
            .unwrap()
    };
    let first = enqueue(&core, id, "first").await;
    until(|| !process.writes.lock().is_empty()).await;
    process.emit(WORK);
    until(|| lookup(&first)["status"] == "acknowledged").await;
    let second = enqueue(&core, id, "second").await;
    until(|| lookup(&second)["holdReason"] == "provider-busy").await;
    release.send(()).unwrap();
    drop(core.operations.write().await);
    assert_eq!(lookup(&first)["status"], "acknowledged");
    assert_eq!(process.writes.lock().len(), 1);
    process.exit();
    exited(core.registry(), id).await;
    core.shutdown().await.unwrap();
}

async fn feed_put(fail: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let process = fake_cursor(&core);
    let row = cursor_row(root);
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    core.registry().adopt(id, process.clone()).unwrap();
    core.registry().finish_initialization(id, false).unwrap();
    process.emit(READY);
    core.registry().persist(&session).await.unwrap();
    let owner = core.clone();
    let release = park(move |wait| {
        let _lock = owner.writers.catalog.lock();
        wait()
    })
    .await;
    let sent = enqueue(&core, id, "only once").await;
    let instruction = text(&sent["id"]);
    let event_count = || {
        fs::read_to_string(root.join("events.jsonl"))
            .unwrap_or_default()
            .matches("session.input")
            .count()
    };
    let current = || {
        store::InstructionStore::new(root)
            .get(instruction)
            .unwrap()
            .unwrap()
    };
    until(|| !process.writes.lock().is_empty()).await;
    until(|| {
        fs::read_to_string(root.join("threads/semantic-transcript.jsonl"))
            .unwrap_or_default()
            .contains("only once")
    })
    .await;
    let path = root.join("sessions/catalog.jsonl");
    let save = root.join("old-catalog");
    if fail {
        fs::rename(&path, &save).unwrap();
        fs::create_dir(&path).unwrap();
    } else {
        sleep(Duration::from_millis(150)).await;
        assert_eq!(event_count(), 0);
        let row = current();
        assert_ne!(row["status"], "rendered");
        assert!(row.get("deliveryAttemptAt").is_some());
        // The slow put may not block an unrelated binding reader.
        let root = root.to_path_buf();
        timeout(
            Duration::from_secs(2),
            writers::spawn(move || {
                store::OrchestratorStore::with_binding_authority(&root, || ()).unwrap();
            }),
        )
        .await
        .unwrap()
        .unwrap();
    }
    release.send(()).unwrap();
    until(|| {
        let row = current();
        row["status"] == "rendered" || row["holdReason"] == "delivery-outcome-unknown"
    })
    .await;
    let row = current();
    if fail {
        fs::remove_dir(&path).unwrap();
        fs::rename(&save, &path).unwrap();
        assert_eq!(row["holdReason"], "delivery-outcome-unknown", "{row}");
        assert!(row.get("deliveryAttemptAt").is_some());
    } else {
        assert_eq!(row["status"], "rendered");
        let catalog = SessionStore::new(root).load().unwrap();
        assert_eq!(catalog[0]["meaningfulUpdatedAt"], row["renderedAt"]);
    }
    let feed = core.feed().unwrap().clone();
    let target = id.to_owned();
    writers::spawn(move || feed.flush_instructions(&target))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(process.writes.lock().len(), 1);
    assert_eq!(event_count(), usize::from(!fail));
    process.exit();
    exited(core.registry(), id).await;
    core.shutdown().await.unwrap();
}
#[tokio::test]
async fn feed_waits_for_catalog_without_holding_authority() {
    feed_put(false).await
}
#[tokio::test]
async fn feed_failed_catalog_keeps_single_attempt() {
    feed_put(true).await
}
