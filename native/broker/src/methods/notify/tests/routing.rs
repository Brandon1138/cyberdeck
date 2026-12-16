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
                Box::new(|_: &Value, _: &str| -> MethodResult {
                    panic!("lost authority during reconciliation")
                }) as Prepared
            }))
        }
    }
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
    let pause = Arc::new(Paused {
        started: Default::default(),
        resume: Default::default(),
    });
    let feed = Arc::new(Feed::with_ports(
        dir.path(),
        Arc::new(Clock(text(&fixture["at"]).into())),
        Arc::new(RuntimePort(pause.clone())),
    ));
    assert!(
        feed.shared
            .coordination
            .feed
            .set(Arc::downgrade(&feed))
            .is_ok()
    );
    feed.serialized(|| feed.put(&row)).unwrap();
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
