use super::*;

#[tokio::test]
async fn guarded_codex_brief_waits_through_startup_and_occupied_composer() {
    let (reg, p, _) = fixture();
    reg.register_adapter(Arc::new(AdapterFake {
        provider: Some("codex"),
        ..Default::default()
    }));
    let session = reg.session(ID).unwrap();
    {
        let mut r = session.lock();
        r.record["generation"] = 1.into();
        r.record["provider"] = "codex".into();
    }
    let open = "\x1b[2J\x1b[H› Ask Codex to do anything\r\nGPT-6-Luna low · /pilot\r\n← for agents · ? for shortcuts";
    let pending = reg.submit_guarded(ID, None, "one request", 1);
    let startup = async {
        p.emit("\x1b[2J\x1b[HConnecting to app-server…");
        sleep(Duration::from_millis(150)).await;
        p.emit(open);
        sleep(Duration::from_millis(150)).await;
        p.emit("\x1b[2J\x1b[H› operator draft\r\n? for shortcuts");
        sleep(Duration::from_millis(550)).await;
        assert!(p.writes.lock().is_empty());
        p.emit(open);
    };
    let (result, _) = tokio::join!(pending, startup);
    result.unwrap();
    assert_eq!(
        &*p.writes.lock(),
        &[Bytes::from_static(b"\x1b[200~one request\x1b[201~\x1b[13u")]
    );
}

#[tokio::test]
async fn guarded_helium_waits_for_a_late_empty_composer_without_resubmitting() {
    let (reg, p, _) = fixture();
    reg.register_adapter(Arc::new(AdapterFake {
        provider: Some("antigravity"),
        ..Default::default()
    }));
    {
        let session = reg.session(ID).unwrap();
        let mut r = session.lock();
        r.record["generation"] = 1.into();
        r.record["provider"] = "antigravity".into();
    }
    let send = reg.submit_guarded(ID, None, "standby", 1);
    let startup = async {
        p.emit("\x1b[2J\x1b[HLoading…");
        sleep(Duration::from_millis(10_150)).await;
        assert!(p.writes.lock().is_empty());
        p.emit("\x1b[2J\x1b[H> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\r\n? for shortcuts auto · Gemini Helium · low");
    };
    let (result, _) = tokio::join!(send, startup);
    result.unwrap();
    assert_eq!(&*p.writes.lock(), &[Bytes::from_static(b"standby\r")]);
}

#[tokio::test]
async fn guarded_delivery_waits_for_a_stable_composer_and_fences_control_and_generation() {
    const OPEN: &str = "\x1b[2J\x1b[H> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\r\n? for shortcuts auto · Gemini Neon · high";
    for mode in ["changed", "controlled", "open", "modal"] {
        let (reg, p, _) = fixture();
        reg.register_adapter(Arc::new(AdapterFake {
            provider: Some("antigravity"),
            ..Default::default()
        }));
        let session = reg.session(ID).unwrap();
        {
            let mut r = session.lock();
            r.record["generation"] = 1.into();
            r.record["provider"] = "antigravity".into();
        }
        let pending = reg.submit_guarded(ID, None, "exact request", 1);
        let event = async {
            p.emit(OPEN);
            sleep(Duration::from_millis(120)).await;
            assert!(p.writes.lock().is_empty());
            match mode {
                "changed" => session.lock().record["generation"] = 2.into(),
                "controlled" => {
                    reg.attach(ID, "human", AttachmentMode::Control, sink())
                        .await
                        .unwrap();
                }
                "modal" => session.lock().record["attentionState"] = "needs-input".into(),
                _ => {
                    p.emit("\x1b[2J\x1b[HLoading…");
                    sleep(Duration::from_millis(540)).await;
                    assert!(p.writes.lock().is_empty());
                    p.emit(OPEN);
                }
            }
        };
        let (result, _) = tokio::join!(pending, event);
        match mode {
            "changed" => assert_eq!(result.unwrap_err().code, "SESSION_NOT_ACTIVE"),
            "controlled" => assert_eq!(result.unwrap_err().code, "NOT_SESSION_CONTROLLER"),
            "modal" => assert_eq!(result.unwrap_err().code, "SESSION_BUSY"),
            _ => {
                result.unwrap();
                assert_eq!(&*p.writes.lock(), &[Bytes::from_static(b"exact request\r")]);
                continue;
            }
        }
        assert!(p.writes.lock().is_empty());
    }
}

#[tokio::test]
async fn serialized_retirement_commits_once_and_gap_fails_closed() {
    let (registry, p, effects) = fixture();
    p.emit(IDLE);
    registry
        .submit_instruction(ID, instruction())
        .await
        .unwrap();
    let session = registry.session(ID).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let out = events.clone();
    let listener = registry.bus.subscribe(move |e| {
        if let SessionUpdate::InstructionState(e) = e {
            out.lock().push(e.clone())
        }
    });
    let (a, b) = tokio::join!(registry.retire_inputs(ID), registry.retire_inputs(ID));
    a.unwrap();
    b.unwrap();
    assert_eq!(session.lock().completed_turns, 1);
    assert_eq!(session.lock().canonical_turns, 0);
    assert_eq!(events.lock().len(), 1);
    assert_eq!(events.lock()[0].state, "undelivered");
    let retired = effects
        .log
        .lock()
        .iter()
        .filter_map(|e| match e {
            Effect::Retire(receipt) => Some(receipt.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].turn_number, 1);
    assert_eq!(retired[0].turns[0].provider_turn_id, "broker-instruction:i");
    assert_eq!(
        retired[0].turns[0].data.as_ref().unwrap()["outcome"],
        "cancelled"
    );
    session.lock().inputs.remember(InstructionTurnTarget {
        instruction_id: "gap".into(),
        expected_turn: 3,
        rendered_at: timestamp(),
    });
    let error = registry.retire_inputs(ID).await.unwrap_err();
    assert_eq!(error.code, "INSTRUCTION_TARGET_RETIREMENT_GAP");
    let held = registry
        .submit_instruction(ID, instruction())
        .await
        .unwrap();
    assert_eq!(
        (held.state, held.hold),
        ("undelivered", Some("input-retirement-failed"))
    );
    assert_eq!(p.writes.lock().len(), 1);
    drop(listener);
}

#[tokio::test]
async fn admission_busy_until_completion_and_duplicate_cannot_clear_new_work() {
    let (registry, p, _) = fixture();
    let session = registry.session(ID).unwrap();
    p.emit(IDLE);
    let epoch = session.lock().epoch;
    let pending = Arc::new(Mutex::new(vec![]));
    let out = pending.clone();
    let _guard = registry.bus.subscribe(move |e| {
        if let SessionUpdate::DeliveryBoundary(id) = e {
            out.lock().push(id.clone())
        }
    });
    let working = "\x1b[2J\x1b[H• Working (0s • esc to interrupt)";
    p.emit(working);
    p.emit(IDLE);
    assert_eq!(
        registry
            .submit_instruction(ID, instruction())
            .await
            .unwrap()
            .hold,
        Some("provider-busy")
    );
    assert!(p.writes.lock().is_empty());
    assert!(pending.lock().is_empty());
    registry
        .record_completion(ID, epoch, 1, true, false)
        .unwrap();
    assert_eq!(*pending.lock(), [ID]);
    assert_eq!(
        registry
            .submit_instruction(ID, instruction())
            .await
            .unwrap()
            .expected_turn,
        Some(2)
    );
    p.emit(working);
    registry
        .record_completion(ID, epoch, 1, true, false)
        .unwrap();
    assert!(session.lock().gate.observed_working);
    assert_eq!(session.lock().inputs.rendered.len(), 1);
    assert_eq!(session.lock().canonical_turns, 1);
}

#[tokio::test]
async fn headless_rejects_all_input_and_settles_after_late_replay() {
    let effects = Arc::new(Effects::default());
    let registry = LiveRegistry::new(effects.clone(), 2048, 20);
    let mut record = record();
    record["profile"] = "scout".into();
    record["scout"] = json!({"transport":"headless-stream-json"});
    let session = registry.insert(record, false).unwrap();
    let p = Arc::new(Fake::default());
    *p.snapshot.lock() = Bytes::from_static(b"single frame\n");
    registry.adopt(ID, p.clone()).unwrap();
    assert_eq!(session.lock().replay.frame_text(), "single frame\n");
    assert_eq!(
        registry
            .write(ID, None, Bytes::new())
            .await
            .unwrap_err()
            .code,
        "SESSION_BUSY"
    );
    assert_eq!(
        registry.submit(ID, None, "no").await.unwrap_err().code,
        "SESSION_BUSY"
    );
    assert_eq!(
        registry
            .submit_instruction(ID, instruction())
            .await
            .unwrap_err()
            .code,
        "SESSION_BUSY"
    );
    assert!(p.writes.lock().is_empty());
    *effects.wait.lock() = Some(Stage::ScoutExit(ProcessExit {
        exit_code: 0,
        signal: None,
    }));
    p.exit(0);
    timeout(Duration::from_secs(8), effects.started.notified())
        .await
        .unwrap();
    assert!(session.lock().terminal_finalizing);
    session.lock().record["scout"]["terminalState"] = "complete".into();
    effects.go.notify_one();
    timeout(Duration::from_secs(8), async {
        while registry.runtime_presence(ID).unwrap() != "absent" {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(registry.get(ID).unwrap()["attentionState"], "done");
    assert!(!session.lock().terminal_finalizing);
}

#[tokio::test]
async fn explicit_no_runtime_and_controller_preempt_retry() {
    let (reg, p, _) = fixture();
    p.emit(IDLE);
    reg.submit_instruction(ID, instruction()).await.unwrap();
    p.emit("\x1b[2J\x1b[H› Standby.\ntab to queue message");
    let s = reg.session(ID).unwrap();
    let (epoch, generation) = {
        let r = s.lock();
        (r.epoch, r.verifier)
    };
    reg.attach(ID, "op", AttachmentMode::Control, sink())
        .await
        .unwrap();
    assert!(!reg.recheck(ID, &s, epoch, generation).await);
    reg.detach(ID, "op").await.unwrap();
    p.emit("\x1b[2J\x1b[H› independently written draft\ntab to queue message");
    assert!(!reg.recheck(ID, &s, epoch, generation).await);
    let replacement = Arc::new(Fake::default());
    s.lock().handle = Some(replacement.clone());
    p.emit("API Error: 401\n");
    p.exit(1);
    assert_eq!(reg.get(ID).unwrap()["executionState"], "active");
    assert!(!s.lock().terminal_finalizing);
    assert_eq!(p.writes.lock().len(), 1);
    s.lock().handle = None;
    assert_eq!(
        reg.resize(ID, None, 80, 30).unwrap_err().code,
        "SESSION_NOT_ACTIVE"
    );
}
#[tokio::test]
async fn shell_fixture_consumes_exact_framed_prompt_through_registry() {
    // No provider launches here. The shell checks every byte the broker sends
    // and exits nonzero for a missing paste wrapper or wrong submission key.
    let script = r#"
        /bin/stty -echo -icanon min 1 time 0 || exit 5
        printf '\033[2J\033[H› Ask Codex to do anything\r\n? for shortcuts'
        received=$(/bin/dd bs=1 count=25 2>/dev/null)
        expected=$(printf '\033[200~Standby.\033[201~\033[13u')
        [ "$received" = "$expected" ] || exit 6
        printf '\033[2J\033[H• Working (0s • esc to interrupt)'
    "#;
    let effects = Arc::new(Effects::default());
    let registry = LiveRegistry::new(effects.clone(), 32 * 1024, 30);
    let provider = Arc::new(AdapterFake::default());
    registry.register_adapter(provider.clone());
    let assembly = SessionRuntimeAssembly::host(registry.clone());
    let plan = LaunchPlan {
        launch: ProviderLaunchSpec {
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: "/".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut record = record();
    let process = assembly
        .spawn_prepared_launch(provider.as_ref(), &mut record, plan, &())
        .await
        .unwrap();
    record["pid"] = process.pid().into();
    let session = registry.insert(record, true).unwrap();
    registry.adopt(ID, process.clone()).unwrap();
    assembly.register_session(&session).await.unwrap();
    registry.finish_initialization(ID, false).unwrap();
    let result = timeout(Duration::from_secs(12), async {
        while !registry.ready_for_instruction(ID).await.unwrap() {
            sleep(Duration::from_millis(5)).await;
        }
        let delivery = registry
            .submit_instruction(ID, instruction())
            .await
            .unwrap();
        assert_eq!(delivery.state, "rendered");
        while registry.runtime_presence(ID).unwrap() != "absent"
            || !provider.cleanup.load(Ordering::SeqCst)
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    if result.is_err() {
        let _ = process.kill(None);
    }
    result.unwrap();
    assert_eq!(registry.get(ID).unwrap()["exitCode"], 0);
    assert_eq!(registry.get(ID).unwrap()["executionState"], "exited");
    assert!(String::from_utf8_lossy(&registry.snapshot(ID).unwrap()).contains("esc to interrupt"));
    let log = effects.log.lock();
    assert!(log.iter().any(
        |e| matches!(e,Effect::Event(v) if v["type"]=="session.input" && v["data"]["bytes"]==25)
    ));
    assert!(log.iter().any(|e| matches!(e, Effect::SweepRetention)));
    // No native or fallback evidence was committed by this fake turn engine.
    assert_eq!(
        registry
            .worker_budget_observation(ID)
            .unwrap()
            .canonical_turns,
        0
    );
}
#[tokio::test]
async fn fatal_observation_releases_delivery_and_operator_quiet_holds() {
    for wake in [false, true] {
        let (registry, p, _) = fixture();
        let held = Arc::new(Mutex::new(Vec::new()));
        let out = held.clone();
        let weak = Arc::downgrade(&registry);
        let _guard = registry.bus.subscribe(move |e| {
            if let SessionUpdate::DeliveryBoundary(id) = e {
                // A boundary callback can read the now-published record synchronously.
                let reg = weak.upgrade().unwrap();
                out.lock()
                    .push(reg.get(id).unwrap()["executionState"].clone());
            }
        });
        if wake {
            p.emit(IDLE);
            let session = registry.session(ID).unwrap();
            session.lock().record["kind"] = "orchestrator".into();
            session.lock().last_operator = Instant::now();
            let mut input = instruction();
            input.source = "broker";
            input.metadata =
                json!({"actorSessionId":ID,"submissionKind":"wake","brokerOwned":true});
            assert_eq!(
                registry
                    .submit_instruction(ID, input)
                    .await
                    .unwrap_err()
                    .code,
                "WAKE_HELD"
            );
        } else {
            assert_eq!(
                registry
                    .submit_instruction(ID, instruction())
                    .await
                    .unwrap()
                    .hold,
                Some("provider-starting")
            );
        }
        p.emit("\r\nYou've hit your usage limit\r\n");
        assert_eq!(*held.lock(), ["errored"]);
        assert_eq!(
            registry.get(ID).unwrap()["termination"]["kind"],
            "session-limit"
        );
        assert!(p.writes.lock().is_empty());
    }
}
#[tokio::test]
async fn contention_waits_for_the_actual_delivery_boundary() {
    let (registry, p, effects) = fixture();
    p.emit(IDLE);
    let boundaries = Arc::new(Mutex::new(Vec::new()));
    let out = boundaries.clone();
    let _guard = registry.bus.subscribe(move |e| {
        if let SessionUpdate::DeliveryBoundary(id) = e {
            out.lock().push(id.clone())
        }
    });
    *effects.wait.lock() = Some(Stage::Reconcile);
    let owner = registry.clone();
    let first = tokio::spawn(async move { owner.submit_instruction(ID, instruction()).await });
    timeout(Duration::from_secs(8), effects.started.notified())
        .await
        .unwrap();
    let second = registry
        .submit_instruction(ID, instruction())
        .await
        .unwrap();
    assert_eq!(second.hold, Some("admission-in-progress"));
    effects.go.notify_one();
    assert_eq!(first.await.unwrap().unwrap().state, "rendered");
    assert!(boundaries.lock().is_empty());
    let session = registry.session(ID).unwrap();
    let epoch = session.lock().epoch;
    registry
        .record_completion(ID, epoch, 1, true, false)
        .unwrap();
    assert_eq!(*boundaries.lock(), [ID]);
    assert_eq!(p.writes.lock().len(), 1);
}

#[tokio::test]
async fn startup_expiry_requires_a_still_unsettled_interactive_surface() {
    for profile in ["initializing", "scout", "native", "cursor"] {
        let reg = LiveRegistry::new(Arc::new(Effects::default()), 4096, 0);
        let mut r = record();
        if profile == "scout" {
            r["profile"] = "scout".into();
            r["scout"] = json!({"transport":"headless-stream-json"});
        }
        let session = reg.insert(r, false).unwrap();
        reg.adopt(ID, Arc::new(Fake::default())).unwrap();
        match profile {
            "native" => session.lock().native_turn_settled = true,
            "cursor" => session.lock().readiness.observed_cursor_work = true,
            _ => {}
        }
        assert_eq!(
            session.lock().awaiting_input_ready(),
            profile == "initializing"
        );
        sleep(Duration::from_millis(25)).await;
        assert_eq!(
            reg.get(ID).unwrap()["attentionState"] == "needs-input",
            profile == "initializing"
        );
    }
}
