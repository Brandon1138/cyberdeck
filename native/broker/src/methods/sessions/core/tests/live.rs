use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_feed_renders_once_then_retires_only_its_reserved_ordinal() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let reg = registry(root);
    let row = rpc_call(&reg, "session.start", &request(root))
        .await
        .unwrap();
    let core = reg.sessions().unwrap();
    let id = text(&row["id"]);
    let live = core.registry();
    let session = live.session(id).unwrap();
    fixture_ready(live, id).await;
    assert!(
        live.ready_for_instruction(id).await.unwrap(),
        "{:?}",
        session.lock().delivery_hold()
    );
    // A redraw after a native receipt cannot consume the next ordinal.
    {
        let mut r = session.lock();
        r.gate.observed_working = true;
        r.activity = ProviderTerminalActivity::AwaitingInput;
        r.revision += 1;
        core.output(&mut r);
        assert!(r.gate.deferred <= r.completed_turns);
        assert!(!r.gate.observed_working);
    }
    let list = rpc_call(&reg, "session.list", &json!({})).await.unwrap();
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["attentionState"], "done");
    let fleet = rpc_call(&reg, "fleet.snapshot", &json!({})).await.unwrap();
    let worker = &fleet["snapshot"]["threads"][0];
    assert_eq!(worker["runtimePresence"], "present", "{worker}");
    assert_eq!(worker["workerTruth"]["completedTurns"], 1);
    assert_eq!(worker["workerTruth"]["terminal"], false);
    let local = rpc_call(
        &reg,
        "local.worker.v1.snapshot",
        &json!({"schemaVersion":1}),
    )
    .await
    .unwrap();
    assert_eq!(local["workers"][0]["lifecycle"]["terminal"], false);
    let feed = core.feed().unwrap().clone();
    let input = json!({"actorSessionId":id,"targetSessionId":id,"message":"local follow-up","messageId":Uuid::new_v4().to_string()});
    let sent = writers::spawn(move || feed.enqueue_broker(&input))
        .await
        .unwrap()
        .unwrap();
    let instruction = text(&sent["id"]);
    let mut store = store::InstructionStore::new(root);
    let mut last = sent.clone();
    for _ in 0..200 {
        if last["status"] == "rendered" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        last = store.get(instruction).unwrap().unwrap();
    }
    assert_eq!(last["status"], "rendered", "{last}");
    assert_eq!(last["expectedTurn"], 2);
    assert_eq!(session.lock().completed_turns, 1);
    assert_eq!(session.lock().inputs.rendered.len(), 1);
    let feed = core.feed().unwrap().clone();
    let target = id.to_owned();
    writers::spawn(move || feed.flush_instructions(&target))
        .await
        .unwrap()
        .unwrap();
    rpc_call(&reg, "session.stopOne", &json!({"sessionId":id}))
        .await
        .unwrap();
    exited(live, id).await;
    core.shutdown().await.unwrap();
    let ledger = core.ledger(id).unwrap();
    assert_eq!(ledger["completedTurns"], 2, "{ledger}");
    assert_eq!(ledger["canonicalTurns"], 1);
    assert_eq!(ledger["turns"][1]["data"]["instructionId"], instruction);
    assert_eq!(ledger["turns"][1]["data"]["outcome"], "cancelled");
    let thread = fs::read_to_string(root.join("threads/semantic-transcript.jsonl")).unwrap();
    assert_eq!(thread.matches("local follow-up").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_reads_bound_launch_receipt_before_first_rpc() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut row = retained(root);
    row["initialInstructionId"] = Uuid::new_v4().to_string().into();
    let id = text(&row["id"]);
    let project = root
        .join("projects")
        .join(store::transcript_lines::claude_project_slug(text(
            &row["cwd"],
        )));
    fs::create_dir_all(&project).unwrap();
    let script = fs::read_to_string(SCRIPT).unwrap();
    let frames = script
        .split('\'')
        .filter(|v| v.starts_with('{'))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(project.join(format!("{id}.jsonl")), frames + "\n").unwrap();
    SessionStore::new(root).put(&row).unwrap();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    assert_eq!(core.ledger(id).unwrap()["canonicalTurns"], 1);
    let session = core.registry().session(id).unwrap();
    assert!(session.lock().inputs.rendered.is_empty());
    assert!(session.lock().handle.is_none());
    assert_eq!(core.get(id).unwrap()["attentionState"], "interrupted");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn scout_capture_is_model_only_and_reads_whole_scalars() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let mut row = retained(work.path());
    let id = text(&row["id"]).to_owned();
    row["profile"] = "scout".into();
    row["scout"] = core.init_scout(&id, &row).await.unwrap();
    let session = core.registry().insert(row, false).unwrap();
    let answer = "CYBERDECK_SCOUT_CARD_BEGIN\nQUESTION\nWhat changed?\nVERDICT\nSUPPORTED\nBASIS\ndirect source\nFINDING\nA finding\nEVIDENCE\n- A line\nCOVERAGE\nOne file\nCYBERDECK_SCOUT_CARD_END\nCYBERDECK_SCOUT_EVIDENCE_BEGIN\nabc🪐\nCYBERDECK_SCOUT_EVIDENCE_END";
    let frame = |role: &str| {
        jsjson::stringify(&json!({"type":"assistant","message":{"role":role,"content":[{"type":"text","text":answer}]}})).unwrap()+"\n"
    };
    assert!(
        card::capture(root, &id, frame("user").as_bytes())
            .unwrap()
            .is_none()
    );
    let captured = card::capture(root, &id, frame("assistant").as_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(captured.state, "complete");
    assert_eq!(
        captured.decision.as_ref().unwrap()["basis"],
        "direct-source"
    );
    assert_eq!(card::collect(root, &id).unwrap().body, captured.body);
    let part = core
        .read_scout_artifact(&id, "evidence", 0, 4)
        .await
        .unwrap();
    assert_eq!(part["nextByte"], 3);
    assert_eq!(part["text"], "abc");
    assert_eq!(
        core.read_scout_artifact(&id, "evidence", 3, 4)
            .await
            .unwrap()["text"],
        "🪐"
    );
    session.lock().record["exitCode"] = 0.into();
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_repaint_cannot_complete_a_launch_and_occupied_frames_do_not_reserve() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let mut row = retained(dir.path());
    row["initialInstructionId"] = Uuid::new_v4().to_string().into();
    let session = core.registry().insert(row, true).unwrap();
    {
        let mut r = session.lock();
        r.gate.observed_working = true;
        r.activity = ProviderTerminalActivity::AwaitingInput;
        core.output(&mut r);
        assert_eq!(r.gate.deferred, 0);
        r.inputs.rendered.clear();
        r.composer.occupied = true;
        core.output(&mut r);
        assert_eq!(r.gate.deferred, 1);
    }
    core.stage(
        Stage::Terminal(ProcessExit {
            exit_code: 0,
            signal: None,
        }),
        session.clone(),
        0,
    )
    .await
    .unwrap();
    {
        let mut r = session.lock();
        assert_eq!(r.gate.deferred, 0);
        assert_eq!(r.completed_turns, 0);
        r.record["exitCode"] = 0.into();
    }
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn duplicate_native_ids_still_own_their_reported_terminal_ordinals() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let row = retained(dir.path());
    let id = text(&row["id"]);
    for n in 1..=2 {
        core.append(
            &json!({"sessionId":id, "kind":"turn", "source":"provider", "text":"native",
            "data":{"provider":"claude","transport":"provider-native","turnNumber":n,
            "semanticTurnId":"claude:repeat","providerOccurredAt":now()}}),
        )
        .unwrap();
    }
    let mut writer = core.sessions.shared.transcript.lock();
    assert!(writer.fallback_claimed(id, "claude", 2).unwrap());
    assert!(!writer.fallback_claimed(id, "claude", 3).unwrap());
    drop(writer);
    let fallback = WorkerTurnObservation {
        session_id: id.into(),
        provider: "claude".into(),
        turn_number: 2,
        turns: vec![ObservedWorkerTurn {
            provider_turn_id: "fallback:2".into(),
            transport: "terminal-replay-fallback".into(),
            provider_occurred_at: now(),
            text: "screen".into(),
            data: None,
        }],
        ..Default::default()
    };
    assert!(core.commit(&fallback).unwrap().is_empty());
    assert_eq!(core.ledger(id).unwrap()["completedTurns"], 1);
    assert_eq!(core.ledger(id).unwrap()["canonicalTurns"], 1);
    let mut fresh = store::ThreadTranscriptStore::new(dir.path());
    assert!(fresh.fallback_claimed(id, "claude", 2).unwrap());
}

#[tokio::test]
async fn admission_counts_pending_workers_and_releases_a_refused_activation() {
    #[derive(Default)]
    struct Refuse {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    impl LaunchHooks for Refuse {
        fn before_spawn<'a>(&'a self, _: &'a Value) -> Task<'a> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                Err(Error::new("DENIED", "rejected before spawn"))
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let owner = reg.sessions().unwrap();
    let params = request(dir.path());
    let gate = Arc::new(Refuse::default());
    let launch = {
        let owner = owner.clone();
        let gate = gate.clone();
        let params = params.clone();
        tokio::spawn(async move { owner.start(params, None, None, None, Some(gate)).await })
    };
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    let denied = rpc_call(&reg, "session.start", &params).await.unwrap_err();
    assert_eq!(denied.code, "MAX_CONCURRENT_WORKERS");
    gate.release.notify_one();
    assert_eq!(launch.await.unwrap().unwrap_err().code, "DENIED");
    assert!(owner.registry().list().is_empty());
    assert!(SessionStore::new(dir.path()).load().unwrap().is_empty());
    let row = rpc_call(&reg, "session.start", &params).await.unwrap();
    let id = text(&row["id"]);
    assert_eq!(
        owner.stop(id, true).await.unwrap_err().code,
        "SESSION_NOT_ACTIVE"
    );
    fixture_ready(owner.registry(), id).await;
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn provisional_launch_anchor_is_only_visible_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut row = retained(root);
    row["executionState"] = "starting".into();
    row["pid"] = 0.into();
    remove(&mut row, "recoveryProcessGroup");
    remove(&mut row, "launchRecord");
    let id = text(&row["id"]);
    {
        let reg = registry(root);
        let core = reg.sessions().unwrap();
        core.registry()
            .effects
            .apply(Effect::Persist(row.clone()))
            .await
            .unwrap();
        assert_eq!(SessionStore::new(root).load().unwrap()[0]["id"], id);
        assert!(core.registry().session(id).is_err());
        assert_eq!(
            rpc_call(&reg, "session.list", &json!({})).await.unwrap(),
            json!([])
        );
        core.shutdown().await.unwrap();
    }
    let reg = registry(root);
    let list = rpc_call(&reg, "session.list", &json!({})).await.unwrap();
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["attentionState"], "interrupted");
    assert_eq!(
        reg.runtime().unwrap().runtime_presence(id).unwrap(),
        "absent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_flush_returns_rendered_without_synthetic_hold() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let reg = registry(root);
    let row = rpc_call(&reg, "session.start", &request(root))
        .await
        .unwrap();
    let id = text(&row["id"]);
    let core = reg.sessions().unwrap();
    fixture_ready(core.registry(), id).await;
    assert!(core.registry().ready_for_instruction(id).await.unwrap());
    let iid = Uuid::new_v4().to_string();
    let input = json!({"id":iid,"actorSessionId":id,"targetSessionId":id,"message":"first flush",
        "messageId":Uuid::new_v4().to_string(),"status":"accepted","brokerOwned":true,"hop":0,"createdAt":now(),"updatedAt":now()});
    // Seed the durable queue without the automatic enqueue flush.
    let mut store = store::InstructionStore::new(root);
    store
        .put(
            &input,
            &store::strigoi::StrigoiStore::for_writes(&core.sessions.shared),
        )
        .unwrap();
    let reply = rpc_call(&reg, "agent.instruction.flush", &json!({"sessionId":id}))
        .await
        .unwrap();
    let saved = store.get(&iid).unwrap().unwrap();
    let journal = fs::read_to_string(root.join("orchestration/instructions.jsonl")).unwrap();
    core.shutdown().await.unwrap();
    assert_eq!(reply[0]["status"], "rendered", "{reply}");
    assert_eq!(reply[0], saved);
    assert_eq!(reply[0]["expectedTurn"], 2);
    assert!(!journal.contains("completion-reconcile-pending"));
    assert_eq!(journal.matches("\"status\":\"rendered\"").count(), 1);
}

#[tokio::test]
async fn live_writer_conditionally_clears_stale_target_before_second_read() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let model = core.model();
    let store = store::FleetDetachStore::new(dir.path());
    let id = Uuid::new_v4().to_string();
    for key in ["operator", "other"] {
        store.record(key, &id).unwrap();
    }
    let resolve = || {
        core.writers
            .dispatch(
                &model,
                "fleet.reattach",
                &json!({"detachIdentity":"operator"}),
            )
            .unwrap()
    };
    assert_eq!(resolve(), json!({"status":"stale"}));
    assert_eq!(resolve(), json!({"status":"none"}));
    assert_eq!(store.latest_session_id("other").unwrap(), Some(id));
    core.shutdown().await.unwrap();
}
