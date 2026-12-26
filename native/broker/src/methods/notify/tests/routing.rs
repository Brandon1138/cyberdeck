use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Clock(String);
impl Stamps for Clock {
    fn now(&self) -> String {
        self.0.clone()
    }
    fn id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

#[derive(Default)]
struct Composer(AtomicUsize);
impl Runtime for Composer {
    fn submit(&self, r: &Value, source: &str) -> Option<MethodResult> {
        assert_eq!(source, "orchestrator");
        self.0.fetch_add(1, Ordering::Relaxed);
        Some(match text(&r["message"]) {
            "ambiguous" => Err(internal("uncertain")),
            "refused" => Err(RpcError::new(
                "SESSION_BUSY",
                "A human controller currently owns this thread",
            )),
            "queued" => Ok(json!({"state":"queued","hold":"observation-changed"})),
            "rendered" => Ok(json!({"state":"rendered","at":r["createdAt"],"expectedTurn":1})),
            mode => panic!("unexpected submission: {mode}"),
        })
    }
}

fn resident_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let resident = jsjson::document(include_str!(
        "../../../../tests/oracles/p2-strigoi/agent.json"
    ))
    .unwrap();
    for path in ["sessions/catalog.jsonl", RESIDENT_LOG] {
        write(dir.path(), path, text(&resident["before"][path]["body"]));
    }
    dir
}

#[test]
fn generation_scoped_attempts_match_ts_journal_and_never_repeat_unknown_input() {
    let fixture = jsjson::document(include_str!(
        "../../../../tests/oracles/p2-close/routing.json"
    ))
    .unwrap();
    for case in rows(&fixture["cases"]) {
        let dir = resident_fixture();
        let runtime = Arc::new(Composer::default());
        let feed = Feed::with_ports(
            dir.path(),
            Arc::new(Clock(text(&fixture["at"]).into())),
            runtime.clone(),
        );
        let log = text(&case["log"]);
        let row = jsjson::document(log.lines().next().unwrap()).unwrap();
        feed.serialized(|| feed.put(&row)).unwrap();
        if case["mode"] == "frozen" {
            feed.admission
                .freeze(&json!({"sessionId":RESIDENT,"incarnation":1,"generation":3}));
        }
        let result = feed.flush_instructions("resident:strigoi");
        if let Some(error) = case.get("error") {
            assert_eq!(result.unwrap_err().message, *error);
        } else {
            result.unwrap();
        }
        feed.flush_instructions(RESIDENT).unwrap();
        assert_eq!(
            runtime.0.load(Ordering::Relaxed),
            num(&case["writes"]) as usize
        );
        let path = dir.path().join("orchestration/instructions.jsonl");
        assert_eq!(fs::read_to_string(&path).unwrap(), log, "{}", case["mode"]);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(feed.evidence.source_pins().unwrap().contains(RESIDENT));
        assert!(!feed.evidence.sources().unwrap().is_empty());
    }
}

#[test]
fn nested_enqueue_defers_until_permit_release_even_after_an_error() {
    let dir = resident_fixture();
    let runtime = Arc::new(Composer::default());
    let feed = Feed::with_ports(dir.path(), Arc::new(System), runtime.clone());
    let result: MethodResult = feed.admitted(RESIDENT, || {
        let row = feed.enqueue_instruction(
            &json!({"actorSessionId":RESIDENT,"targetSessionId":RESIDENT,"message":"rendered"}),
        )?;
        assert_eq!(row["status"], "accepted");
        assert_eq!(runtime.0.load(Ordering::Relaxed), 0);
        Err(internal("after acceptance"))
    });
    assert_eq!(result.unwrap_err().message, "after acceptance");
    assert_eq!(runtime.0.load(Ordering::Relaxed), 1);
    assert_eq!(
        feed.instruction_list(Some(RESIDENT)).unwrap()[0]["status"],
        "rendered"
    );
}

#[test]
fn terminal_recovery_observes_instruction_before_final_receipt() {
    let dir = resident_fixture();
    let registry = MethodRegistry::for_state_mode(
        &AppPaths {
            app_state_directory: dir.path().into(),
            broker_socket_path: dir.path().join("unused.sock"),
        },
        None,
        true,
    )
    .unwrap();
    let feed = registry.feed.unwrap();
    let row = feed
        .enqueue_instruction(
            &json!({"actorSessionId":RESIDENT,"targetSessionId":RESIDENT,"message":"test"}),
        )
        .unwrap();
    assert_eq!(row["status"], "undelivered");
    assert!(row.get("submissionAttempt").is_none());
    let events = feed.shared.transcript.lock().read(RESIDENT, 0, 10).unwrap();
    assert_eq!(
        events["events"][0]["data"],
        json!({"instructionState":"undelivered","holdReason":"worker-terminal",
        "executionState":"exited","source":"orchestrator","instructionId":row["id"]})
    );
}

fn seeded_delivery(runtime: Arc<dyn Runtime>) -> (tempfile::TempDir, Arc<Feed>, String) {
    let dir = resident_fixture();
    let fixture = jsjson::document(include_str!(
        "../../../../tests/oracles/p2-close/routing.json"
    ))
    .unwrap();
    let rendered = rows(&fixture["cases"])
        .iter()
        .find(|r| r["mode"] == "rendered")
        .unwrap();
    let row = jsjson::document(text(&rendered["log"]).lines().next().unwrap()).unwrap();
    let feed = Arc::new(Feed::with_ports(
        dir.path(),
        Arc::new(Clock(text(&fixture["at"]).into())),
        runtime,
    ));
    assert!(
        feed.shared
            .coordination
            .feed
            .set(Arc::downgrade(&feed))
            .is_ok()
    );
    feed.serialized(|| feed.put(&row)).unwrap();
    (dir, feed, text(&rendered["log"]).to_owned())
}

#[tokio::test]
async fn freeze_during_preparation_prevents_render_without_an_attempt_fence() {
    struct Paused {
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }
    struct RuntimePort(Arc<Paused>);
    impl Runtime for RuntimePort {
        fn prepare_delivery(&self, _: &str) -> Option<Preparation> {
            let pause = self.0.clone();
            Some(Box::pin(async move {
                pause.started.notify_one();
                pause.resume.notified().await;
                Box::new(|_: &Value, _: &str| -> Result<Render> {
                    panic!("lost authority during reconciliation")
                }) as Prepared
            }))
        }
    }
    let pause = Arc::new(Paused {
        started: Default::default(),
        resume: Default::default(),
    });
    let (_dir, feed, _) = seeded_delivery(Arc::new(RuntimePort(pause.clone())));
    let rpc = tokio::spawn(feed.clone().flush_rpc(RESIDENT.into()));
    tokio::time::timeout(Duration::from_secs(5), pause.started.notified())
        .await
        .unwrap();
    let other = feed.clone();
    let freeze = tokio::task::spawn_blocking(move || {
        other
            .admission
            .freeze(&json!({"sessionId":RESIDENT,"incarnation":1,"generation":3}));
        other
            .serialized(|| other.instruction_list(Some(RESIDENT)))
            .unwrap()
    });
    let pending = tokio::time::timeout(Duration::from_secs(5), freeze)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending[0]["status"], "accepted");
    assert!(pending[0].get("submissionAttempt").is_none());
    pause.resume.notify_one();
    let reply = rpc.await.unwrap().unwrap();
    assert_eq!(reply[0]["holdReason"], "STRIGOI_FROZEN");
    assert!(reply[0].get("submissionAttempt").is_none());
    feed.drain_flushes().await;
}

#[tokio::test]
async fn flush_and_shutdown_wait_for_unlocked_settlement_without_a_second_attempt() {
    struct Deferred {
        started: Arc<tokio::sync::Notify>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }
    impl Runtime for Deferred {
        fn prepare_delivery(&self, _: &str) -> Option<Preparation> {
            let started = self.started.clone();
            let release = self.release.lock().take().expect("single preparation");
            Some(Box::pin(async move {
                Box::new(move |row: &Value, _: &str| {
                    let at = row["createdAt"].clone();
                    Ok(Render::Written(Box::new(move || {
                        started.notify_one();
                        release.recv_timeout(Duration::from_secs(10)).unwrap();
                        Ok(json!({"state":"rendered","at":at,"expectedTurn":1}))
                    })))
                }) as Prepared
            }))
        }
    }

    let (release, wait) = std::sync::mpsc::channel();
    let port = Arc::new(Deferred {
        started: Default::default(),
        release: Mutex::new(Some(wait)),
    });
    let (dir, feed, golden) = seeded_delivery(port.clone());
    let rpc = tokio::spawn(feed.clone().flush_rpc(RESIDENT.into()));
    tokio::time::timeout(Duration::from_secs(5), port.started.notified())
        .await
        .unwrap();
    // Both the mutation permit and binding authority must already be free.
    let other = feed.clone();
    let probe = tokio::task::spawn_blocking(move || {
        other
            .admission
            .freeze(&json!({"sessionId":RESIDENT,"incarnation":1,"generation":3}));
        assert!(other.flush_instructions(RESIDENT).unwrap().is_empty());
        other
            .serialized(|| other.instruction_list(Some(RESIDENT)))
            .unwrap()
    });
    let pending = tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending[0]["status"], "accepted");
    assert_eq!(pending[0]["submissionAttempt"]["outcome"], "unknown");
    assert!(!rpc.is_finished());
    let drain = feed.drain_flushes();
    tokio::pin!(drain);
    assert!(futures::poll!(&mut drain).is_pending());
    release.send(()).unwrap();
    let reply = rpc.await.unwrap().unwrap();
    drain.await;
    assert_eq!(
        reply[0],
        jsjson::parse(golden.lines().last().unwrap()).unwrap()
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("orchestration/instructions.jsonl")).unwrap(),
        golden
    );
}

#[derive(Default)]
struct Occupied {
    free: std::sync::atomic::AtomicBool,
    lost: std::sync::atomic::AtomicBool,
    written: Mutex<Vec<String>>,
}
impl Runtime for Occupied {
    fn submit(&self, r: &Value, _: &str) -> Option<MethodResult> {
        if self.lost.load(Ordering::Relaxed) {
            return Some(Err(internal("uncertain")));
        }
        if !self.free.load(Ordering::Relaxed) {
            // The exact shape that LiveFeed gives a composer hold.
            let code = "wake-composer-occupied";
            return Some(Err(RpcError::new(code, code)));
        }
        self.written.lock().push(text(&r["message"]).into());
        Some(Ok(
            json!({"state":"rendered","at":r["createdAt"],"expectedTurn":1}),
        ))
    }
}

fn notice(feed: &Feed) -> Value {
    feed.enqueue_broker(
        &json!({"actorSessionId":RESIDENT,"targetSessionId":RESIDENT,
        "messageId":uuid::Uuid::new_v4(),"message":"notice","submissionKind":"wake",
        "wake":{"controllerId":"orchestrator:resident:strigoi","cursor":1,"notificationIds":[]}}),
    )
    .unwrap()
}

#[test]
fn a_held_wake_was_never_written_and_does_not_strand_the_resident_queue() {
    let dir = resident_fixture();
    let runtime = Arc::new(Occupied::default());
    let feed = Feed::with_ports(dir.path(), Arc::new(System), runtime.clone());
    let id = notice(&feed)["id"].clone();
    feed.flush_instructions(RESIDENT).unwrap();
    let held = feed.instruction(text(&id)).unwrap().unwrap();
    assert_eq!(held["status"], "queued", "{held}");
    assert_eq!(held["holdReason"], "wake-composer-occupied", "{held}");
    assert_eq!(held["submissionAttempt"]["outcome"], "refused", "{held}");
    let next = feed
        .enqueue_instruction(
            &json!({"actorSessionId":RESIDENT,"targetSessionId":RESIDENT,"message":"next"}),
        )
        .unwrap();
    assert_eq!(next["status"], "queued", "{next}");
    assert!(runtime.written.lock().is_empty());

    runtime.free.store(true, Ordering::Relaxed);
    // A rendered head still owns the composer until its turn is acknowledged.
    feed.flush_instructions(RESIDENT).unwrap();
    assert_eq!(*runtime.written.lock(), ["notice"]);
    feed.instruction_state(
        &json!({"sessionId":RESIDENT,"instructionId":id,"state":"completed","at":System.now()}),
    )
    .unwrap();
    feed.flush_instructions(RESIDENT).unwrap();
    assert_eq!(*runtime.written.lock(), ["notice", "next"]);
}

#[test]
fn only_the_operator_can_retire_a_notice_with_an_unknown_outcome() {
    let dir = resident_fixture();
    let runtime = Arc::new(Occupied::default());
    runtime.lost.store(true, Ordering::Relaxed);
    let feed = Feed::with_ports(dir.path(), Arc::new(System), runtime.clone());
    let withdraw = |r: &Value| {
        feed.serialized(|| {
            feed.withdraw(
                &json!({"instructionId":r["id"],"targetSessionId":r["targetSessionId"],
                "messageId":r["messageId"],"reason":"fixture","authority":{"path":"/fixture","sha256":"0".repeat(64)}}),
            )
        })
        .unwrap()
    };
    let _ = feed.enqueue_broker(
        &json!({"actorSessionId":RESIDENT,"targetSessionId":RESIDENT,
        "messageId":uuid::Uuid::new_v4(),"message":"notice","submissionKind":"wake",
        "wake":{"controllerId":"orchestrator:resident:strigoi","cursor":1,"notificationIds":[]}}),
    );
    let _ = feed.flush_instructions(RESIDENT);
    let stuck = feed.instruction_list(Some(RESIDENT)).unwrap()[0].clone();
    assert_eq!(stuck["submissionAttempt"]["outcome"], "unknown", "{stuck}");
    // The broker's own cleanup must not call an uncertain write cancelled.
    feed.withdraw_wake(stuck.clone()).unwrap();
    assert_ne!(
        feed.instruction(text(&stuck["id"])).unwrap().unwrap()["status"],
        "cancelled"
    );
    let gone = withdraw(&stuck);
    assert_eq!(gone["outcome"], "CANCELLED", "{gone}");
    assert_eq!(
        gone["instruction"]["submissionAttempt"]["outcome"],
        "unknown"
    );

    // An ordinary message could hold work, so its uncertain write stays put.
    let _ = feed.enqueue_instruction(
        &json!({"actorSessionId":RESIDENT,"targetSessionId":RESIDENT,"message":"work"}),
    );
    let _ = feed.flush_instructions(RESIDENT);
    let rows = feed.instruction_list(Some(RESIDENT)).unwrap();
    let work = rows.iter().find(|r| r["message"] == "work").unwrap();
    assert_eq!(work["submissionAttempt"]["outcome"], "unknown", "{work}");
    assert_eq!(withdraw(work)["outcome"], "TOO_LATE");
}
