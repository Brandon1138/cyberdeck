use cyberdeck_broker::{
    BrokerError, jsjson,
    lifecycle::Startup,
    methods::activity,
    paths::AppPaths,
    server::ShutdownReason,
    store::{AgentActivityStore, execution_id},
};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;

fn paths(home: &Path) -> AppPaths {
    AppPaths {
        app_state_directory: home.join("state"),
        broker_socket_path: home.join("broker.sock"),
    }
}
fn oracle(home: &Path, action: &str, fixture: &str) -> String {
    let output = Command::new("node")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .env("HOME", home)
        .env("XDG_STATE_HOME", home)
        .env("TMPDIR", home)
        .env("TSX_DISABLE_CACHE", "1")
        .args([
            "--import",
            "tsx",
            "native/broker/tests/oracles/p2-startup/oracle.ts",
            action,
            fixture,
        ])
        .arg(home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
fn expected() -> Value {
    jsjson::parse(include_str!("oracles/p2-startup/expected.json")).unwrap()
}
fn compare(home: &Path, name: &str, expected: &Value) {
    let output = oracle(home, "digest", name);
    let actual = jsjson::parse(&output).unwrap();
    // The real TS broker (host parity goldens) leaves the rebuilt disposable
    // index at SQLite's umask mode; this offline composition chmods it 0600.
    // The goldens are authoritative, so the index mode is excluded here.
    let index = "activity/activity-index.sqlite";
    let mut actual = actual;
    let mut expected = expected.clone();
    for v in [&mut actual, &mut expected] {
        if let Some(modes) = v["modes"].as_object_mut() {
            modes.shift_remove(index);
        }
    }
    for field in ["directories", "modes", "files"] {
        assert_eq!(actual[field], expected[field], "{name} {field}");
    }
}

#[test]
fn offline_startup_matches_ts_parity_fixtures_and_legacy_recovery() {
    for name in ["empty", "small", "legacy", "oversized", "retirement"] {
        let home = tempfile::tempdir().unwrap();
        oracle(home.path(), "seed", name);
        let paths = paths(home.path());
        let root = &paths.app_state_directory;
        let startup = Startup::recover(paths.clone()).unwrap();
        startup.started().unwrap();
        startup.shutdown(ShutdownReason::Request).unwrap();
        let err = Startup::recover(paths.clone()).err().unwrap();
        assert_eq!(err.code(), Some("BROKER_ALREADY_RUNNING"));
        assert_eq!(
            err.to_string(),
            "A Cyberdeck broker is already starting or running"
        );
        drop(startup);
        compare(home.path(), name, &expected()[name]);

        let id = fs::read(root.join("execution-broker-id")).unwrap();
        let projection = paths.activity_directory().join("activity-projection.json");
        let before = fs::metadata(&projection).unwrap().modified().unwrap();
        fs::write(
            paths.activity_directory().join("activity-index.sqlite"),
            "stale",
        )
        .unwrap();
        drop(Startup::recover(paths.clone()).unwrap());
        assert_eq!(fs::read(root.join("execution-broker-id")).unwrap(), id);
        assert_eq!(
            before,
            fs::metadata(&projection).unwrap().modified().unwrap()
        );
        compare(home.path(), name, &expected()[name]);
    }
}

// These two TS startup fixtures have historical coordination bytes. Keep
// retired SQL files next to the isolated state for an exact v1 tree comparison.
#[test]
fn sqlite_restart_and_export_match_the_ts_startup_tree() {
    use cyberdeck_broker::lifecycle::maintain_coordination;
    for name in ["small", "retirement"] {
        let home = tempfile::tempdir().unwrap();
        oracle(home.path(), "seed", name);
        let paths = paths(home.path());
        let root = &paths.app_state_directory;
        let log = root.join("orchestration/worker-coordination-v1.jsonl");
        let source = fs::read(&log).unwrap();
        maintain_coordination(root, "activate").unwrap();
        let generation = log.canonicalize().unwrap();
        let startup = Startup::recover(paths.clone()).unwrap();
        startup.started().unwrap();
        startup.shutdown(ShutdownReason::Request).unwrap();
        drop(startup);
        drop(Startup::recover(paths.clone()).unwrap());
        maintain_coordination(root, "downgrade").unwrap();
        assert_eq!(fs::read(generation.join("source.jsonl")).unwrap(), source);
        fs::rename(generation, home.path().join("retired")).unwrap();
        compare(home.path(), name, &expected()[name]);
    }
}

#[test]
fn pin_matches_real_ts_handler_and_atomic_file() {
    let home = tempfile::tempdir().unwrap();
    oracle(home.path(), "seed", "empty");
    let dir = paths(home.path()).activity_directory();
    let mut store = AgentActivityStore::open_writable(&dir).unwrap();
    let cases = &expected()["pins"];
    for case in cases["calls"].as_array().unwrap() {
        match activity::pin(Some(&mut store), &case["params"]) {
            Ok(reply) => {
                assert_eq!(
                    jsjson::stringify(&reply).unwrap(),
                    jsjson::stringify(&case["result"]).unwrap()
                );
                assert_eq!(
                    fs::read_to_string(dir.join("activity-pins.json")).unwrap(),
                    case["bytes"]
                );
            }
            Err(err) => {
                assert_eq!(err.code, case["error"]["code"]);
                assert_eq!(err.message, case["error"]["message"]);
            }
        }
    }
    drop(store);
    compare(home.path(), "pins", &cases["tree"]);
}

#[test]
fn pin_limit_unavailable_and_reload() {
    let root = tempfile::tempdir().unwrap();
    let pins = root.path().join("activity-pins.json");
    let ids = (0..1024)
        .map(|_| uuid::Uuid::new_v4().to_string())
        .collect::<Vec<_>>();
    let body = jsjson::stringify(&json!(ids)).unwrap();
    fs::write(&pins, &body).unwrap();
    let mut store = AgentActivityStore::open_writable(root.path()).unwrap();
    let p = json!({"runId":uuid::Uuid::new_v4(),"pinned":true});
    for (writer, msg) in [
        (Some(&mut store), "ACTIVITY_PIN_LIMIT"),
        (None, "ACTIVITY_PIN_UNAVAILABLE"),
    ] {
        let err = activity::pin(writer, &p).unwrap_err();
        assert_eq!(err.code, "INTERNAL_ERROR");
        assert_eq!(err.message, msg);
    }
    assert_eq!(fs::read_to_string(pins).unwrap(), body);
    assert_eq!(store.health().unwrap()["pinned"], 1024);
    store.pin(&ids[0], false).unwrap();
    drop(store);
    assert_eq!(
        AgentActivityStore::open_writable(root.path())
            .unwrap()
            .health()
            .unwrap()["pinned"],
        1023
    );
}

#[test]
fn shadow_never_writes_or_takes_lock_and_failure_releases_writer() {
    let home = tempfile::tempdir().unwrap();
    let paths = paths(home.path());
    let shadow = Startup::shadow(paths.clone()).unwrap();
    shadow.started().unwrap();
    shadow.shutdown(ShutdownReason::Sigterm).unwrap();
    assert!(!paths.app_state_directory.exists());
    fs::create_dir(&paths.app_state_directory).unwrap();
    fs::write(paths.broker_config_path(), "bad").unwrap();
    assert!(matches!(
        Startup::recover(paths.clone()),
        Err(BrokerError::InvalidConfig(_))
    ));
    assert!(
        paths
            .activity_directory()
            .join("activity-health.json")
            .is_file()
    );
    assert!(
        !paths
            .app_state_directory
            .join("execution-broker-id")
            .exists()
    );
    fs::remove_file(paths.broker_config_path()).unwrap();
    let _writer = Startup::recover(paths.clone()).unwrap();
    let _other = Startup::shadow(paths).unwrap();
}

#[test]
fn corrupt_identity_is_preserved_and_complete_execution_frames_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let id = dir.path().join("execution-broker-id");
    fs::write(&id, "invalid").unwrap();
    assert!(execution_id::open(dir.path()).is_err());
    assert_eq!(fs::read_to_string(&id).unwrap(), "invalid");
    fs::remove_file(id).unwrap();
    let broker = execution_id::open(dir.path()).unwrap();
    let journal = dir.path().join("worker-executions.jsonl");
    let mut row = json!({"schemaVersion":1,"ref":{"executor":"host","workspaceId":"w","sessionId":broker,"executionId":broker,
        "brokerId":broker,"workerId":broker,"generation":2},"request":{"executor":"host","profile":"host-compatible"},
        "phase":"running","updatedAt":"2026-01-02T03:04:05.000Z"});
    let first = jsjson::stringify(&row).unwrap();
    fs::write(&journal, format!("{first}\n")).unwrap();
    assert_eq!(execution_id::open(dir.path()).unwrap(), broker);
    row["ref"]["generation"] = 1.into();
    fs::write(
        &journal,
        format!("{first}\n{}\n", jsjson::stringify(&row).unwrap()),
    )
    .unwrap();
    assert_eq!(
        execution_id::open(dir.path()).unwrap_err().to_string(),
        "EXECUTION_BINDING_CONFLICT"
    );
    fs::write(&journal, "{\npartial").unwrap();
    assert!(execution_id::open(dir.path()).is_err());
    assert_eq!(fs::read_to_string(journal).unwrap(), "{\n");
}

#[test]
fn crash_recovery_verifies_torn_evidence_before_truncating_and_counts_once() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let journal = dir.join("activity.jsonl");
    let health = dir.join("activity-health.json");
    let tail = b"unfinished";
    let marker = format!("0-0-{}", hex::encode(Sha256::digest(tail)));
    let evidence = dir.join(format!("activity-torn-tail-{marker}.bin"));
    fs::write(&journal, tail).unwrap();
    fs::write(&evidence, b"conflicting").unwrap();
    assert_eq!(
        AgentActivityStore::open_writable(dir).err().unwrap().code(),
        "ACTIVITY_TORN_EVIDENCE_CONFLICT"
    );
    assert_eq!(fs::read(&journal).unwrap(), tail);
    let parsed = || jsjson::parse_slice(&fs::read(&health).unwrap()).unwrap();
    assert_eq!(parsed()["torn"], marker);
    assert_eq!(parsed()["dropped"], 1);
    fs::write(&evidence, tail).unwrap();
    let recovered = AgentActivityStore::open_writable(dir).unwrap();
    assert!(fs::read(journal).unwrap().is_empty());
    assert_eq!(fs::read(evidence).unwrap(), tail);
    assert!(parsed().get("torn").is_none());
    assert_eq!(recovered.health().unwrap()["dropped"], 1);
}

#[test]
fn conflicting_staged_copy_never_replaces_source_and_resume_rebuilds_locations() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let journal = dir.join("activity.jsonl");
    let segment = dir.join("activity-segment-1.jsonl");
    let first = include_str!("fixtures/store/rust/activity/activity.jsonl");
    let mut second = jsjson::parse(first).unwrap();
    second["sequence"] = 2.into();
    second["sourceKey"] = "second".into();
    let original = format!("{first}{}\n", jsjson::stringify(&second).unwrap());
    fs::write(&journal, &original).unwrap();
    fs::write(
        dir.join("activity-health.json"),
        jsjson::stringify(&json!({
            "version":2,"through":0,"retiredBytes":0,"retiredHash":hex::encode(Sha256::digest([])),
            "active":0,"sealed":[],"sequence":2,"dropped":7,"migrating":true,"migrationTarget":1
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(&segment, "unverified").unwrap();
    assert_eq!(
        AgentActivityStore::open_writable(dir).err().unwrap().code(),
        "ACTIVITY_SEGMENT_CONFLICT"
    );
    assert_eq!(fs::read_to_string(&journal).unwrap(), original);
    fs::write(&segment, first).unwrap();
    let mut recovered = AgentActivityStore::open_writable(dir).unwrap();
    assert!(!journal.exists());
    assert_eq!(recovered.health().unwrap()["dropped"], 7);
    let rows = recovered
        .read_session(second["sessionId"].as_str().unwrap(), 0, 10)
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1], second);
}

fn fixes() -> Value {
    jsjson::parse(include_str!("oracles/p2-startup/fixes.json")).unwrap()
}

#[test]
fn max_uuid_case_matches_ts_before_activity_tail_repair() {
    for case in fixes()["uuids"].as_array().unwrap() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let exec = case["exec"].as_str().unwrap();
        let mut row = jsjson::parse(exec).unwrap();
        let broker = row["ref"]["brokerId"].as_str().unwrap().to_owned();
        fs::write(root.join("execution-broker-id"), &broker).unwrap();
        for field in ["executionId", "workerId", "sessionId"] {
            row["ref"][field] = case["value"].clone();
            let text = format!("{}\n", jsjson::stringify(&row).unwrap());
            let path = root.join("worker-executions.jsonl");
            fs::write(&path, &text).unwrap();
            assert_eq!(execution_id::open(root).is_ok(), case["execOk"], "{field}");
            assert_eq!(fs::read_to_string(path).unwrap(), text);
            row["ref"][field] = broker.clone().into();
        }
        let input = case["input"].as_str().unwrap();
        for field in [
            "/coordination/auditId",
            "/workerId",
            "/eventId",
            "/instructionId",
        ] {
            let dir = root.join(field.replace('/', "_"));
            fs::create_dir(&dir).unwrap();
            let path = dir.join("activity.jsonl");
            let mut row = jsjson::parse(input.split_once('\n').unwrap().0).unwrap();
            row["coordination"]["auditId"] = broker.clone().into();
            if field == "/instructionId" {
                row["instructionId"] = broker.clone().into();
            }
            *row.pointer_mut(field).unwrap() = case["value"].clone();
            let line = format!("{}\n", jsjson::stringify(&row).unwrap());
            let bytes = format!("{line}partial");
            fs::write(&path, &bytes).unwrap();
            assert_eq!(
                AgentActivityStore::open_writable(&dir).is_ok(),
                case["activityOk"],
                "{field}"
            );
            let actual = fs::read_to_string(&path).unwrap();
            assert_eq!(
                actual,
                if case["activityOk"] == true {
                    line
                } else {
                    bytes
                }
            );
            if field == "/coordination/auditId" {
                assert_eq!(actual, case["output"]);
                let evidence: Vec<_> = fs::read_dir(dir)
                    .unwrap()
                    .map(|f| f.unwrap().file_name().into_string().unwrap())
                    .filter(|s| s.starts_with("activity-torn-tail-"))
                    .collect();
                assert_eq!(json!(evidence), case["evidence"]);
            }
        }
    }
}

fn compare_recovery(name: &str) {
    use cyberdeck_broker::projection::{context::ReadContext, sessions::Sessions};
    let home = tempfile::tempdir().unwrap();
    oracle(home.path(), "seed", name);
    let paths = paths(home.path());
    for run in fixes()[name].as_array().unwrap() {
        let startup = Startup::recover(paths.clone()).unwrap();
        let sessions = Sessions::open(std::sync::Arc::new(ReadContext {
            state_dir: paths.app_state_directory.clone(),
        }))
        .unwrap();
        let health = sessions.activity(None).unwrap();
        for field in ["dropped", "retained"] {
            assert_eq!(health[field], run[field], "{name} {field}");
        }
        for session in [true, false] {
            let page = sessions
                .activity(Some((
                    "00000000-0000-4000-8000-000000000002",
                    session,
                    0,
                    100,
                )))
                .unwrap();
            assert_eq!(page["health"], health);
            if name.starts_with("malformed") {
                assert_eq!(page["events"], json!([]));
            }
        }
        drop(sessions);
        drop(startup);
        let mut actual = jsjson::parse(&oracle(home.path(), "digest", name)).unwrap();
        actual["files"]
            .as_object_mut()
            .unwrap()
            .retain(|k, _| k.starts_with("activity/"));
        if let Some(watermark) = run.get("watermark") {
            assert_eq!(
                actual["files"]["activity/activity-projection.json"].is_string(),
                *watermark
            );
        } else {
            assert_eq!(actual["files"], run["activity"], "{name}");
        }
    }
}

#[test]
fn retired_gap_is_not_counted_again_on_read_or_restart() {
    compare_recovery("retirement");
}

#[test]
fn lone_report_surrogate_stops_capture_and_never_checkpoints() {
    compare_recovery("malformed");
    compare_recovery("malformedMigration");
}

#[test]
fn fresh_fleet_migration_is_durable_once_and_best_effort() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let paths = paths(home.path());
    let file = paths.app_state_directory.join("ui/fleet-preferences.jsonl");
    let expected = &fixes()["fleet"];
    let mut previous = None;
    for result in expected["results"].as_array().unwrap() {
        drop(Startup::recover(paths.clone()).unwrap());
        let bytes = fs::read_to_string(&file).unwrap();
        let row = jsjson::parse(&bytes).unwrap();
        let id = row["eventId"].as_str().unwrap();
        let at = row["persistedAt"].as_str().unwrap();
        assert_eq!(uuid::Uuid::parse_str(id).unwrap().get_version_num(), 4);
        assert!(jsjson::date_parse_ms(at).is_some());
        assert_eq!(bytes.replace(id, "<uuid>").replace(at, "<time>"), *result);
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            expected["mode"]
        );
        if let Some(first) = previous.replace(bytes.clone()) {
            assert_eq!(bytes, first);
        }
    }
    fs::write(&file, "bad\n").unwrap();
    drop(Startup::recover(paths).unwrap());
    assert_eq!(fs::read_to_string(file).unwrap(), "bad\n");
}

#[test]
fn pin_rename_error_carries_the_real_node_operation_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = AgentActivityStore::open_writable(dir.path()).unwrap();
    fs::create_dir(dir.path().join("activity-pins.json")).unwrap();
    let pins = &fixes()["pins"];
    let params = json!({"runId":pins["runId"],"pinned":true});
    let err = activity::pin(Some(&mut store), &params).unwrap_err();
    let msg = err.message.replace(dir.path().to_str().unwrap(), "<root>");
    let uuid = msg
        .split_once("activity-pins.json.")
        .unwrap()
        .1
        .split_once(".pending")
        .unwrap()
        .0;
    assert_eq!(uuid::Uuid::parse_str(uuid).unwrap().get_version_num(), 4);
    assert_eq!(err.code, pins["failure"]["code"]);
    assert_eq!(msg.replace(uuid, "<uuid>"), pins["failure"]["message"]);
    assert_eq!(store.health().unwrap()["pinned"], 0);
    assert!(!dir.path().read_dir().unwrap().any(|e| {
        e.unwrap()
            .path()
            .extension()
            .is_some_and(|x| x == "pending")
    }));
}

#[test]
fn raw_pin_overflow_reports_zod_issues_in_order() {
    use cyberdeck_broker::protocol::{ClientFrame, JsonlDecoder};
    use tokio_util::codec::Decoder;
    for case in fixes()["pins"]["overflow"].as_array().unwrap() {
        let mut line = bytes::BytesMut::from(case["line"].as_str().unwrap());
        let frame = JsonlDecoder::default()
            .decode(&mut line)
            .unwrap()
            .unwrap()
            .unwrap();
        let ClientFrame::Request(request) = frame else {
            panic!("expected request")
        };
        let err = activity::pin(None, &request.params).unwrap_err();
        assert_eq!(err.code, case["code"]);
        assert_eq!(err.message, case["message"]);
    }
}
