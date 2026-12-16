mod evidence;
mod live;
mod timing;
use super::*;
use crate::{
    paths::AppPaths,
    protocol::{ClientFrame, RequestFrame, ServerFrame},
    server::Connection,
};
use std::fs;

const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/rt-session-core.sh"
);
const GOLDEN: &str = include_str!("../../../../tests/oracles/rt-session-core/expected.json");

struct Fake;
impl ProviderSessionAdapter for Fake {
    fn id(&self) -> &str {
        "claude"
    }
    fn build_launch_spec(&self, record: &Value, _: Option<&str>) -> Result<LaunchPlan> {
        let cwd = text(&record["cwd"]);
        let dir = Path::new(cwd)
            .join("projects")
            .join(store::transcript_lines::claude_project_slug(cwd));
        fs::create_dir_all(&dir)?;
        let conversation = dir.join(format!("{}.jsonl", text(&record["id"])));
        let mut launch = ProviderLaunchSpec {
            executable: "/bin/sh".into(),
            cwd: cwd.into(),
            args: vec![SCRIPT.into()],
            ..Default::default()
        };
        launch
            .env
            .insert("TRANSCRIPT".into(), conversation.to_string_lossy().into());
        Ok(LaunchPlan {
            launch,
            files: vec![],
        })
    }
    fn build_resume_spec(&self, r: &Value) -> Result<LaunchPlan> {
        self.build_launch_spec(r, None)
    }
}

fn paths(root: &Path) -> AppPaths {
    AppPaths {
        app_state_directory: root.into(),
        broker_socket_path: root.join("unused"),
    }
}
pub(super) fn registry(root: &Path) -> MethodRegistry {
    let registry = MethodRegistry::for_state_mode(&paths(root), Some(1), true).unwrap();
    registry.runtime().unwrap().register_adapter(Arc::new(Fake));
    registry
}
async fn rpc_call(reg: &MethodRegistry, method: &str, params: &Value) -> MethodResult {
    let (connection, _rx) = Connection::new();
    let input = ClientFrame::Request(RequestFrame {
        id: 1,
        method: method.into(),
        params: RawValue::from_string(jsjson::stringify(params).unwrap()).unwrap(),
    });
    match reg.dispatch(&connection, input).await {
        ServerFrame::Response { outcome, .. } => outcome,
        _ => panic!("expected response"),
    }
}
// Do not race a TERM request against /bin/sh installing its fixture trap.
async fn fixture_ready(live: &LiveRegistry, id: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !String::from_utf8_lossy(&live.snapshot(id).unwrap()).contains("shift+tab") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
async fn exited(reg: &LiveRegistry, id: &str) {
    let s = reg.session(id).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while s.lock().record["exitCode"].is_null() {
            tokio::time::sleep(Duration::from_millis(10)).await
        }
        let tail = s.lock().exit_tail.clone();
        drop(tail.lock().await);
    })
    .await
    .unwrap_or_else(|_| {
        let r = s.lock();
        panic!(
            "child exit timeout. generation={}, state={}, finalizing={}, code={}",
            r.record["generation"],
            r.record["executionState"],
            r.terminal_finalizing,
            r.record["exitCode"]
        )
    });
}
fn request(root: &Path) -> Value {
    json!({"provider":"claude","cwd":root,"detached":true,"sandbox":"read-only","ignored":true})
}

struct Fixture<'a> {
    id: &'a str,
    root: &'a Path,
    pid: u64,
}
impl Fixture<'_> {
    fn normalize(&self, row: &Value) -> String {
        fn visit(f: &Fixture<'_>, v: &mut Value) {
            match v {
                Value::String(s) if s == f.id => *s = "@SESSION@".into(),
                Value::String(s) if s == SCRIPT => *s = "@SCRIPT@".into(),
                Value::String(s) if Some(s.as_str()) == f.root.to_str() => *s = "@ROOT@".into(),
                Value::String(s) if Uuid::parse_str(s).is_ok() => *s = "@UUID@".into(),
                Value::String(s)
                    if s.len() == 24 && s.ends_with('Z') && jsjson::date_parse_ms(s).is_some() =>
                {
                    *s = "@TIME@".into()
                }
                Value::Object(o) => {
                    for (k, v) in o {
                        if matches!(k.as_str(), "recoveryProcessGroup" | "pid") && v == f.pid {
                            *v = 12345.into()
                        } else {
                            visit(f, v)
                        }
                    }
                }
                Value::Array(a) => {
                    for item in a {
                        visit(f, item)
                    }
                }
                _ => (),
            }
        }
        let mut row = row.clone();
        visit(self, &mut row);
        jsjson::stringify(&row).unwrap()
    }
    fn rows(&self, file: &str) -> Vec<String> {
        let data = fs::read_to_string(self.root.join(file)).unwrap();
        assert_eq!(data.ends_with('\n'), file.ends_with(".jsonl"), "{file}");
        data.lines()
            .map(|line| {
                let value = jsjson::parse(line).unwrap();
                assert_eq!(jsjson::stringify(&value).unwrap(), line);
                self.normalize(&value)
            })
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_replay_reconcile_stop_matches_typescript() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let reg = registry(root);
    let live = reg.runtime().unwrap();
    let result = rpc_call(&reg, "session.start", &request(root))
        .await
        .unwrap();
    let id = text(&result["id"]);
    let params = json!({"sessionId":id});
    let fixture = Fixture {
        id,
        root,
        pid: result["pid"].as_u64().unwrap(),
    };
    let expected = jsjson::parse(GOLDEN).unwrap();
    assert_eq!(fixture.normalize(&result), expected["started"]);
    fixture_ready(&live, id).await;
    live.ready_for_instruction(id).await.unwrap();
    live.ready_for_instruction(id).await.unwrap();
    let core = reg.sessions().unwrap();
    let ledger = core.ledger(id).unwrap();
    assert_eq!(ledger["completedTurns"], 1);
    assert_eq!(ledger["canonicalTurns"], 1);
    assert_eq!(core.worker_truth(id).unwrap()["completedTurns"], 1);
    assert_eq!(
        rpc_call(&reg, "session.resume", &params)
            .await
            .unwrap_err()
            .code,
        "SESSION_ALREADY_ACTIVE"
    );
    assert_eq!(
        rpc_call(&reg, "session.start", &request(root))
            .await
            .unwrap_err()
            .code,
        "MAX_CONCURRENT_WORKERS"
    );
    let stopped = rpc_call(&reg, "session.stop", &params).await.unwrap();
    exited(&live, id).await;
    assert_eq!(fixture.normalize(&stopped), expected["stopped"]);
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    for (name, mode) in expected["modes"].as_object().unwrap() {
        let path = root.join(name.replace("@SESSION@", id));
        let bits = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(format!("{bits:o}"), text(mode), "{name}");
    }
    let digest = format!(
        "{:x}",
        Sha256::digest(jsjson::to_vec(&result["launchRecord"]).unwrap())
    );
    let catalog: Vec<_> = fixture
        .rows("sessions/catalog.jsonl")
        .iter()
        .map(|line| line.replace(&digest, "@LAUNCH_HASH@"))
        .collect();
    assert_eq!(json!(catalog), expected["catalog"]);
    assert_eq!(
        fixture.normalize(&SessionStore::new(root).load().unwrap()[0]),
        expected["final"]
    );
    assert_eq!(json!(fixture.rows("events.jsonl")), expected["events"]);
    assert_eq!(
        json!(fixture.rows("threads/semantic-transcript.jsonl")),
        expected["thread"]
    );
    assert_eq!(
        json!(fixture.rows(&format!("threads/turn-ledgers/{id}.json"))),
        expected["ledger"]
    );
    let resumed = rpc_call(&reg, "session.resume", &params).await.unwrap();
    assert_eq!(resumed["generation"], 2);
    assert_ne!(resumed["pid"], result["pid"]);
    fixture_ready(&live, id).await;
    assert_eq!(
        rpc_call(&reg, "session.stopOne", &params).await.unwrap(),
        json!({"stopped":true})
    );
    exited(&live, id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn shadow_and_validation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let shadow = MethodRegistry::for_state_mode(&paths(root), None, false).unwrap();
    assert!(shadow.runtime().is_none());
    for name in [
        "session.start",
        "session.startWithPrompt",
        "session.stop",
        "session.stopOne",
        "session.resume",
    ] {
        assert_eq!(
            rpc_call(&shadow, name, &json!({})).await.unwrap_err().code,
            "METHOD_NOT_FOUND"
        );
    }
    let reg = registry(root);
    let mut invalid = request(root);
    invalid["cwd"] = "relative".into();
    let error = rpc_call(&reg, "session.start", &invalid).await.unwrap_err();
    assert!(
        error.message.contains("cwd must be an absolute path"),
        "{error:?}"
    );
    invalid["cwd"] = json!(root.join("missing"));
    assert_eq!(
        rpc_call(&reg, "session.start", &invalid)
            .await
            .unwrap_err()
            .code,
        "INVALID_SESSION_CWD"
    );
    assert!(reg.runtime().unwrap().list().is_empty());
}

#[tokio::test]
async fn validation_matches_typescript_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let expected = jsjson::parse(GOLDEN).unwrap();
    for case in expected["refusals"].as_array().unwrap() {
        let err = rpc_call(&reg, text(&case["method"]), &case["params"])
            .await
            .unwrap_err();
        assert_eq!(err.code, "INVALID_REQUEST");
        assert_eq!(err.message, text(&case["message"]), "{}", case["method"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_wait_and_shutdown_preserve_completed_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reg = registry(root);
    let mut params = request(root);
    params["initialPrompt"] = "local prompt".into();
    let row = rpc_call(&reg, "session.startWithPrompt", &params)
        .await
        .unwrap();
    let id = text(&row["id"]);
    let core = reg.sessions().unwrap();
    let lookup = json!({"sessionId":id});
    assert_eq!(
        rpc_call(&reg, "session.delete", &lookup)
            .await
            .unwrap_err()
            .code,
        "SESSION_STILL_ACTIVE"
    );
    let requested = vec![(id.into(), 1)];
    let batch = core
        .wait_for_worker_results(&requested, Duration::from_secs(8), 1200)
        .await
        .unwrap();
    assert_eq!(batch["timedOut"], false, "{batch}");
    assert_eq!(batch["results"][0]["retrieval"], "fresh");
    assert_eq!(batch["results"][0]["provenance"], "provider-transcript");
    assert_eq!(batch["results"][0]["text"], "Local fixture answer");
    let replay = core
        .wait_for_worker_results(&requested, Duration::ZERO, 1200)
        .await
        .unwrap();
    assert_eq!(replay["results"][0]["retrieval"], "replay");
    let next = core
        .wait_for_worker_results(&[(id.into(), 2)], Duration::ZERO, 1200)
        .await
        .unwrap();
    assert_eq!(next["timedOut"], true);
    core.shutdown().await.unwrap();
    let record = SessionStore::new(root).load().unwrap().remove(0);
    assert_eq!(record["attentionState"], "done");
    assert_eq!(record["executionState"], "cancelled");
    assert!(!record["exitCode"].is_null());
    let content = fs::read_to_string(root.join("threads/semantic-transcript.jsonl")).unwrap();
    let first = jsjson::parse(content.lines().next().unwrap()).unwrap();
    assert_eq!(first["kind"], "prompt");
    assert_eq!(first["source"], "human");
    assert_eq!(first["text"], "local prompt");
    assert_eq!(first["data"], json!({"initial":true}));
}

fn retained(root: &Path) -> Value {
    let id = Uuid::new_v4().to_string();
    let expected = jsjson::parse(GOLDEN).unwrap();
    let mut record = jsjson::parse(
        text(&expected["started"])
            .replace("@ROOT@", root.to_str().unwrap())
            .replace("@SESSION@", &id)
            .replace("@TIME@", &now())
            .replace("@SCRIPT@", SCRIPT)
            .as_str(),
    )
    .unwrap();
    // This synthetic pre-executor catalog has no matching execution journal.
    remove(&mut record, "execution");
    record["pid"] = i32::MAX.into();
    record["recoveryProcessGroup"] = i32::MAX.into();
    record
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_never_adopts_pid_and_deletion_cannot_race_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let row = retained(root);
    let id = text(&row["id"]);
    SessionStore::new(root).put(&row).unwrap();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let session = core.registry().session(id).unwrap();
    assert!(session.lock().handle.is_none());
    assert_eq!(core.get(id).unwrap()["attentionState"], "interrupted");
    assert_eq!(SessionStore::new(root).load().unwrap()[0]["exitCode"], -1);
    let params = json!({"sessionId":id});
    let launch = session.lock().launch_tail.clone();
    let barrier = launch.lock().await;
    let owner = core.clone();
    let target = id.to_owned();
    let delete = tokio::spawn(async move { owner.delete(target).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !session.lock().deleting {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    assert_eq!(
        rpc_call(&reg, "session.resume", &params)
            .await
            .unwrap_err()
            .code,
        "SESSION_NOT_FOUND"
    );
    drop(barrier);
    assert_eq!(delete.await.unwrap().unwrap()["deleted"], true);
    assert!(core.registry().session(id).is_err());
    assert!(SessionStore::new(root).load().unwrap().is_empty());
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn original_semantic_receipt_never_proves_a_different_retirement() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let row = retained(dir.path());
    let mut target = InstructionTurnTarget {
        instruction_id: Uuid::new_v4().to_string(),
        expected_turn: 1,
        rendered_at: now(),
    };
    let first = target.cancellation(&row);
    core.retire(&first).unwrap();
    core.retire(&first).unwrap();
    target.expected_turn = 2;
    let retry = target.cancellation(&row);
    let receipts = core.commit(&retry).unwrap();
    assert_eq!(receipts[0]["data"]["turnNumber"], 1);
    assert_eq!(
        core.retire(&retry).unwrap_err().code,
        "INSTRUCTION_TARGET_RETIREMENT_FAILED"
    );
    assert_eq!(core.ledger(text(&row["id"])).unwrap()["completedTurns"], 1);
    assert_eq!(
        fs::read_to_string(dir.path().join("threads/semantic-transcript.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn older_and_unstamped_native_turns_do_not_consume_rendered_input() {
    use crate::runtime::input::RenderedInstruction;
    let rendered = [RenderedInstruction::restored(InstructionTurnTarget {
        instruction_id: "fixture".into(),
        expected_turn: 2,
        rendered_at: "2026-12-16T03:00:00.000Z".into(),
    })];
    let turn = |id: &str, at: &str| ObservedWorkerTurn {
        provider_turn_id: id.into(),
        provider_occurred_at: at.into(),
        transport: "provider-native".into(),
        ..Default::default()
    };
    let state = generation::Generation::default();
    let mut obs = WorkerTurnObservation {
        turn_number: 2,
        native_source_available: Some(true),
        turns: vec![
            turn("a", "2026-12-16T02:59:59.999Z"),
            turn("b", "bad"),
            turn("c", "2026-12-16T03:00:01.000Z"),
            turn("c", "2026-12-16T03:00:02.000Z"),
        ],
        ..Default::default()
    };
    let mut missing = obs.clone();
    state.filter(&mut missing, &rendered);
    assert!(missing.turns.is_empty());
    obs.native_activity_evidence = Some(json!({"occurredAt":"2026-12-16T03:00:01.000Z"}));
    state.filter(&mut obs, &rendered);
    assert_eq!(obs.turns.len(), 1);
    assert_eq!(obs.turns[0].provider_turn_id, "c");
}
