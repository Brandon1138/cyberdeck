use super::*;
use crate::{
    paths::AppPaths,
    protocol::{ClientFrame, RequestFrame, ServerFrame},
    server::Connection,
    store::WorkerCoordinationStore,
};
use std::fs;
use std::{
    io::{BufWriter, Write},
    path::Path,
    time::{Duration, Instant},
};

const RUN: &str = "00000000-0000-4000-8000-000000000002";
const SESSION: &str = "00000000-0000-4000-8000-000000000003";

fn paths(home: &Path) -> AppPaths {
    AppPaths {
        app_state_directory: home.join("state"),
        broker_socket_path: home.join("unused"),
    }
}

// Same registration sequence as Startup::recover, without listen or feed timers.
fn writable(paths: &AppPaths, mut store: Option<AgentActivityStore>) -> MethodRegistry {
    let mut registry = MethodRegistry::for_state_mode(paths, None, true).unwrap();
    let ctx = Arc::new(ReadContext {
        state_dir: paths.app_state_directory.clone(),
    });
    if let Some(writer) = &mut store {
        let state = WorkerCoordinationStore::new(&ctx.state_dir).load().unwrap();
        writer.reconcile(&state);
    }
    register(&mut registry, ctx, store, Arc::new(()));
    registry
}

async fn call(
    registry: &MethodRegistry,
    conn: &Connection,
    method: &str,
    params: Value,
) -> MethodResult {
    let frame = ClientFrame::Request(RequestFrame {
        id: 1,
        method: method.into(),
        params: RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
    });
    let ServerFrame::Response { outcome, .. } = registry.dispatch(conn, frame).await else {
        panic!("no response")
    };
    outcome
}

fn seed(dir: &Path, count: u64) -> AgentActivityStore {
    // Bootstrap a v2 manifest so setup doesn't measure a legacy migration.
    drop(AgentActivityStore::open_writable(dir).unwrap());
    let mut out = BufWriter::new(fs::File::create(dir.join("activity.jsonl")).unwrap());
    let mut event = json!({
        "schemaVersion":1,"eventId":RUN,"sequence":0,"sourceKey":"",
        "runId":RUN,"workerId":RUN,"sessionId":SESSION,
        "observedAt":"2026-12-12T00:00:00.000Z","kind":"worker.lifecycle",
        "provenance":"broker","coverage":"complete-for-source",
        "operation":"lifecycle","outcome":"observed"
    });
    for i in 1..=count {
        event["eventId"] = format!("00000000-0000-4000-8004-{i:012}").into();
        event["sequence"] = i.into();
        event["sourceKey"] = format!("fixture:{i}").into();
        writeln!(out, "{}", jsjson::stringify(&event).unwrap()).unwrap();
    }
    out.flush().unwrap();
    drop(out);
    AgentActivityStore::open_writable(dir).unwrap()
}

#[tokio::test]
async fn first_writable_read_reuses_index() {
    assert_index_reuse(32).await;
}

#[tokio::test]
#[cfg_attr(
    debug_assertions,
    ignore = "large fixture setup takes minutes in debug builds"
)]
async fn first_writable_read_reuses_index_for_200k_frames() {
    assert_index_reuse(200_000).await;
}

async fn assert_index_reuse(n: u64) {
    let home = tempfile::tempdir().unwrap();
    let paths = paths(home.path());
    let dir = paths.activity_directory();
    let registry = writable(&paths, Some(seed(&dir, n)));
    let (conn, _rx) = Connection::new();

    // A second open (even with a private SQLite index) would see this pin.
    fs::write(
        dir.join("activity-pins.json"),
        jsjson::stringify(&json!([RUN])).unwrap(),
    )
    .unwrap();
    // Consulting coordination replay again would now fail, even without reopening activity.
    fs::write(
        paths
            .app_state_directory
            .join("orchestration/worker-coordination-v1.jsonl"),
        b"invalid\n",
    )
    .unwrap();
    let params = json!({"runId":RUN,"afterSequence":n-2,"limit":1});
    let start = Instant::now();
    let page = call(&registry, &conn, "activity.read", params)
        .await
        .unwrap();
    let elapsed = start.elapsed();
    eprintln!("first activity.read ({n} indexed frames): {elapsed:?}");
    assert_eq!(page["events"].as_array().unwrap().len(), 1);
    assert_eq!(page["events"][0]["sequence"], n - 1);
    assert_eq!(page["health"]["retained"], n);
    assert_eq!(page["health"]["pinned"], 0);
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");

    let by_session = call(
        &registry,
        &conn,
        "activity.readSession",
        json!({"sessionId":SESSION,"afterSequence":n-2,"limit":1}),
    )
    .await
    .unwrap();
    assert_eq!(by_session, page);
    assert_eq!(
        call(&registry, &conn, "activity.health", Value::Null)
            .await
            .unwrap(),
        page["health"]
    );
}

#[tokio::test]
async fn shadow_keeps_the_projection_on_obstructed_index() {
    let home = tempfile::tempdir().unwrap();
    let paths = paths(home.path());
    let dir = paths.activity_directory();
    drop(seed(&dir, 4));
    // Only the writable open needs to replace the named index.
    let index = dir.join("activity-index.sqlite");
    fs::remove_file(&index).unwrap();
    fs::create_dir(&index).unwrap();
    let store = AgentActivityStore::open_writable(&dir).ok();
    assert!(store.is_none());

    let shadow = MethodRegistry::for_state(&paths, None).unwrap();
    let (conn, _rx) = Connection::new();
    let page = call(
        &shadow,
        &conn,
        "activity.readSession",
        json!({"sessionId":SESSION}),
    )
    .await
    .unwrap();
    assert_eq!(page["health"]["retained"], 4);
    assert_eq!(page["events"].as_array().unwrap().len(), 4);
    let params = json!({"runId":RUN,"pinned":true});
    assert_eq!(
        call(&shadow, &conn, PIN, params.clone())
            .await
            .unwrap_err()
            .code,
        "METHOD_NOT_FOUND"
    );

    assert!(index.is_dir());
}

#[tokio::test]
async fn failed_writable_open_disables_capture_and_counts_drops() {
    let home = tempfile::tempdir().unwrap();
    let paths = paths(home.path());
    let dir = paths.activity_directory();
    drop(seed(&dir, 4));
    let index = dir.join("activity-index.sqlite");
    fs::remove_file(&index).unwrap();
    fs::create_dir(&index).unwrap();
    let state_dir = paths.app_state_directory.clone();
    let mut startup =
        tokio::task::spawn_blocking(move || crate::lifecycle::Startup::recover(paths))
            .await
            .unwrap()
            .unwrap();
    let fallback = &mut startup.methods;
    let (conn, _rx) = Connection::new();
    let health = json!({"degraded":true,"dropped":1,"retained":0,"uncertain":true});
    assert_eq!(
        call(fallback, &conn, "activity.read", json!({"runId":RUN}))
            .await
            .unwrap(),
        json!({"events":[],"health":health})
    );
    for method in ["activity.read", "activity.readSession", PIN] {
        assert_eq!(
            call(fallback, &conn, method, json!({}))
                .await
                .unwrap_err()
                .code,
            "INVALID_REQUEST"
        );
    }
    assert_eq!(
        call(
            fallback,
            &conn,
            "activity.readSession",
            json!({"sessionId":SESSION})
        )
        .await
        .unwrap_err(),
        RpcError::new("INTERNAL_ERROR", "ACTIVITY_SESSION_CAPTURE_UNAVAILABLE")
    );
    let shared = fallback.reads(Arc::new(ReadContext { state_dir }));
    let row = json!({"subjects":[{"subjectId":RUN,"resources":{"sessionId":SESSION}}],"audits":[{"subjectId":RUN,"auditId":"one"},{"subjectId":SESSION,"auditId":"two"}]});
    shared
        .coordination
        .activity
        .lock()
        .as_mut()
        .unwrap()
        .committed(&row, &Default::default());
    assert_eq!(
        call(fallback, &conn, "activity.health", Value::Null)
            .await
            .unwrap()["dropped"],
        3
    );
    let params = json!({"runId":RUN,"pinned":true});
    assert_eq!(
        call(fallback, &conn, PIN, params).await.unwrap_err(),
        RpcError::new("INTERNAL_ERROR", "ACTIVITY_PIN_UNAVAILABLE")
    );
    tokio::task::spawn_blocking(move || startup.shutdown(crate::server::ShutdownReason::Sigterm))
        .await
        .unwrap()
        .unwrap();
    assert!(index.is_dir());
}

#[tokio::test]
async fn pages_and_validation_match_shadow_and_follow_pins() {
    let home = tempfile::tempdir().unwrap();
    let paths = paths(home.path());
    let registry = writable(&paths, Some(seed(&paths.activity_directory(), 5)));
    let (conn, _rx) = Connection::new();
    for pinned in [false, true, false] {
        let params = json!({"runId":RUN,"pinned":pinned});
        call(&registry, &conn, PIN, params).await.unwrap();
        let shadow = MethodRegistry::for_state(&paths, None).unwrap();
        for (method, params) in [
            (
                "activity.read",
                json!({"runId":RUN,"afterSequence":2,"limit":2}),
            ),
            ("activity.readSession", json!({"sessionId":SESSION})),
            ("activity.readSession", json!({"sessionId":RUN})),
            ("activity.health", Value::Null),
            (
                "activity.read",
                json!({"runId":"bad","limit":0,"other":true}),
            ),
            (
                "activity.readSession",
                json!({"afterSequence":-1,"limit":1001}),
            ),
        ] {
            let expected = call(&shadow, &conn, method, params.clone()).await;
            let actual = call(&registry, &conn, method, params).await;
            let bytes = |value: Value| jsjson::stringify(&value).unwrap();
            assert_eq!(actual.map(bytes), expected.map(bytes), "{method}");
        }
    }

    // A changed segment must surface the store error, never a fresh replay.
    fs::write(paths.activity_directory().join("activity.jsonl"), b"").unwrap();
    let err = call(&registry, &conn, "activity.read", json!({"runId":RUN}))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        RpcError::new("INTERNAL_ERROR", "ACTIVITY_JOURNAL_CHANGED")
    );
}

fn node(home: &Path, script: &str, input: &Value) -> Value {
    use std::process::{Command, Stdio};
    let mut child = Command::new("node")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("XDG_STATE_HOME", home)
        .env("TSX_DISABLE_CACHE", "1")
        .args(["--import", "tsx", "--input-type=module", "--eval", script])
        .arg(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(jsjson::stringify(input).unwrap().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    jsjson::parse_slice(&output.stdout).unwrap()
}

// Use the B2 seed and normalizer directly, including phase 2 object key order.
#[tokio::test]
async fn writable_activity_matches_b2_goldens() {
    let home = tempfile::tempdir().unwrap();
    let paths = paths(home.path());
    let times = node(
        home.path(),
        r#"
        import { withSeed } from './scripts/broker-parity/fixtures.ts'
        import { cp } from 'node:fs/promises'
        await withSeed('small', async ({state, seedTimes}) => {
            await cp(state, process.argv[1] + '/state', {recursive:true})
            process.stdout.write(JSON.stringify([...seedTimes]))
        })
    "#,
        &Value::Null,
    );
    let store = AgentActivityStore::open_writable(&paths.activity_directory()).unwrap();
    let registry = writable(&paths, Some(store));
    let (conn, _rx) = Connection::new();
    for name in ["local", "p2-activity"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../../test/fixtures/broker-parity/golden/{name}.json"
        ));
        let golden = jsjson::parse_slice(&fs::read(path).unwrap()).unwrap();
        let scenario = &golden["scenario"];
        let mut responses = Vec::new();
        let mut expected = golden["transcript"].clone();
        if name == "local" {
            expected["responses"] = json!(&expected["responses"].as_array().unwrap()[3..6]);
        }
        for (i, request) in scenario["requests"].as_array().unwrap().iter().enumerate() {
            let method = request["method"].as_str().unwrap();
            if !method.starts_with("activity.") {
                continue;
            }
            let outcome = call(&registry, &conn, method, request["params"].clone()).await;
            let response = ServerFrame::Response {
                id: i as u64 + 2,
                outcome,
            };
            let bytes = crate::protocol::encode_frame(&response).unwrap();
            responses.push(jsjson::parse_slice(&bytes).unwrap());
        }
        let actual = node(
            home.path(),
            r#"
            import { Normalizer } from './scripts/broker-parity/normalize.ts'
            import { readFileSync } from 'node:fs'
            const [spec,times,responses] = JSON.parse(readFileSync(0,'utf8'))
            const n = new Normalizer(process.argv[1],spec,times)
            process.stdout.write(JSON.stringify(n.transcript({responses,pushes:[]})))
        "#,
            &json!([scenario, times, responses]),
        );
        assert_eq!(actual, expected, "{name}");
    }
}

#[test]
fn empty_poll_checks_revision_params_and_fresh_health() {
    let home = tempfile::tempdir().unwrap();
    let mut store = AgentActivityStore::open_writable(home.path()).unwrap();
    let fixture = jsjson::parse(include_str!(
        "../../../tests/oracles/perf-reads/activity.json"
    ))
    .unwrap();
    let run = fixture["runId"].as_str().unwrap();
    let raw = RawValue::from_string(jsjson::stringify(&json!({"runId":run})).unwrap()).unwrap();
    let mut last = None;
    let method = "activity.read";
    let mut poll = |s: &mut AgentActivityStore, name, params: &RawValue, mode| {
        poll_page(s, &mut last, name, params, mode)
            .transpose()
            .unwrap()
    };
    assert!(poll(&mut store, method, &raw, Access::Inline).is_none());
    let first = poll(&mut store, method, &raw, Access::Blocking).unwrap();
    assert_eq!(first["events"], json!([]));
    let hit = poll(&mut store, method, &raw, Access::Inline).unwrap();
    assert_eq!(
        jsjson::stringify(&first).unwrap(),
        jsjson::stringify(&hit).unwrap()
    );
    assert!(poll(&mut store, "activity.readSession", &raw, Access::Inline).is_none());
    assert!(poll(&mut store, method, RawValue::NULL, Access::Inline).is_none());
    store.pin(run, true).unwrap();
    let pinned = poll(&mut store, method, &raw, Access::Inline).unwrap();
    assert_eq!(pinned["health"]["pinned"], 1);
    assert!(
        store
            .capture_projection(fixture["steps"][6][1].clone())
            .unwrap()
    );
    assert!(poll(&mut store, method, &raw, Access::Inline).is_none());
    let page = poll(&mut store, method, &raw, Access::Blocking).unwrap();
    assert_eq!(page["events"][0]["runId"], run);
    assert!(poll(&mut store, method, &raw, Access::Inline).is_none());
}

mod contention;
