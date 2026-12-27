use super::*;
#[path = "subscriptions_tests.rs"]
mod more;
use crate::{
    paths::AppPaths,
    protocol::{RequestFrame, encode_frame},
    runtime::{self, Instruction, LaunchPlan, ProviderLaunchSpec, ProviderSessionAdapter},
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};
use tokio::{
    sync::mpsc::Receiver,
    time::{Duration, sleep, timeout},
};
use uuid::Uuid;

const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/rt-session-io.sh"
);
const ID: &str = "00000000-0000-4000-8000-000000000123";
const LOCAL: &str = "local.worker.v1.command";
const JOURNAL: &str = "orchestration/worker-coordination-v1.jsonl";
fn golden() -> Value {
    jsjson::parse(include_str!(
        "../../tests/oracles/rt-session-io/expected.json"
    ))
    .unwrap()
}

struct Echo;
impl ProviderSessionAdapter for Echo {
    fn id(&self) -> &str {
        "codex"
    }
    fn build_launch_spec(&self, r: &Value, _: Option<&str>) -> runtime::Result<LaunchPlan> {
        Ok(LaunchPlan {
            launch: ProviderLaunchSpec {
                executable: "/bin/sh".into(),
                cwd: text(&r["cwd"]).into(),
                args: vec![SCRIPT.into()],
                ..Default::default()
            },
            files: vec![],
        })
    }
    fn build_resume_spec(&self, r: &Value) -> runtime::Result<LaunchPlan> {
        self.build_launch_spec(r, None)
    }
}

pub(crate) fn registry(path: &Path, live: bool) -> MethodRegistry {
    let paths = AppPaths {
        app_state_directory: path.to_owned(),
        broker_socket_path: path.join("unused"),
    };
    let reg = MethodRegistry::for_state_mode(&paths, Some(3), live).unwrap();
    if let Some(runtime) = reg.runtime() {
        runtime.register_adapter(Arc::new(Echo));
    }
    reg
}
fn raw(v: &Value) -> Box<RawValue> {
    RawValue::from_string(jsjson::stringify(v).unwrap()).unwrap()
}
async fn dispatch(reg: &MethodRegistry, c: &Connection, method: &str, p: &Value) -> ServerFrame {
    reg.dispatch(
        c,
        ClientFrame::Request(RequestFrame {
            id: 1,
            method: method.into(),
            params: raw(p),
        }),
    )
    .await
}
async fn call(reg: &MethodRegistry, c: &Connection, method: &str, p: &Value) -> Value {
    let ServerFrame::Response { outcome, .. } = dispatch(reg, c, method, p).await else {
        panic!()
    };
    outcome.unwrap_or_else(|e| panic!("{method} {e:?}"))
}
fn wire(frame: ServerFrame) -> String {
    String::from_utf8(encode_frame(&frame).unwrap()).unwrap()
}
async fn receive(rx: &mut Receiver<ServerFrame>) -> ServerFrame {
    timeout(Duration::from_secs(8), rx.recv())
        .await
        .unwrap()
        .unwrap()
}
async fn wait(condition: impl Fn() -> bool) {
    timeout(Duration::from_secs(8), async {
        while !condition() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}
pub(crate) async fn start(root: &Path, reg: &MethodRegistry, c: &Connection) -> String {
    let row = call(
        reg,
        c,
        "session.start",
        &json!({"provider":"codex","cwd":root,"detached":true,"sandbox":"read-only"}),
    )
    .await;
    let id = text(&row["id"]);
    let runtime = reg.runtime().unwrap();
    wait(|| runtime.snapshot(id).unwrap() == b"Fixture ready\r\n"[..]).await;
    id.into()
}
fn normalized(mut v: Value, root: &Path) -> String {
    fn replace(v: &mut Value, root: &Path) {
        match v {
            Value::String(s) if s == SCRIPT => *s = "@SCRIPT@".into(),
            Value::String(s) if s == root.to_str().unwrap() => *s = "@ROOT@".into(),
            Value::String(s) if Uuid::parse_str(s).is_ok() => *s = "@UUID@".into(),
            Value::String(s)
                if s.len() == 24 && s.ends_with('Z') && jsjson::date_parse_ms(s).is_some() =>
            {
                *s = "@TIME@".into()
            }
            Value::Array(values) => {
                for v in values {
                    replace(v, root)
                }
            }
            Value::Object(values) => {
                for (k, v) in values {
                    if matches!(k.as_str(), "pid" | "recoveryProcessGroup") && v.is_number() {
                        *v = 43210.into()
                    } else {
                        replace(v, root)
                    }
                }
            }
            _ => {}
        }
    }
    replace(&mut v, root);
    jsjson::stringify(&v).unwrap()
}
fn normalized_frame(frame: ServerFrame, root: &Path) -> String {
    let line = wire(frame);
    let parsed = jsjson::parse(&line).unwrap();
    assert_eq!(jsjson::stringify(&parsed).unwrap() + "\n", line);
    normalized(parsed, root) + "\n"
}
fn rows(root: &Path, file: &str) -> Vec<String> {
    let data = fs::read_to_string(root.join(file)).unwrap();
    assert!(data.ends_with('\n'));
    data.lines()
        .map(|line| {
            let parsed = jsjson::parse(line).unwrap();
            assert_eq!(jsjson::stringify(&parsed).unwrap(), line);
            normalized(parsed, root)
        })
        .collect()
}
fn modes(root: &Path, files: &[&str]) {
    let expected = golden();
    for file in files {
        let mode = fs::metadata(root.join(file)).unwrap().permissions().mode() & 0o777;
        assert_eq!(format!("{mode:o}"), expected["modes"][*file], "{file}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_pty_replay_input_detach_and_stop_match_typescript() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let reg = registry(root, true);
    let (main, mut m) = Connection::new();
    let (watch, mut w) = Connection::new();
    let (other, _rx) = Connection::new();
    let id = start(root, &reg, &main).await;
    let p = json!({"sessionId":id});
    let want = &golden()["io"];
    let result = call(
        &reg,
        &main,
        "session.attach",
        &json!({"sessionId":id,"detachIdentity":"  user  "}),
    )
    .await;
    assert_eq!(normalized(result, root), want["attached"]);
    let watched = call(
        &reg,
        &watch,
        "session.watch",
        &json!({"sessionId":id,"detachIdentity":"watcher"}),
    )
    .await;
    assert_eq!(normalized(watched, root), want["watched"]);
    assert!(m.try_recv().is_err() && w.try_recv().is_err());
    let live = reg.runtime().unwrap();
    assert!(
        live.submit_instruction(&id, Instruction::new("defer"))
            .await
            .unwrap_err()
            .instruction_refused
    );
    for (client, method, field, params) in [
        (&other, "session.attach", "busy", p.clone()),
        (
            &other,
            "session.send",
            "refused",
            json!({"sessionId":id,"data":"QQ=="}),
        ),
        (
            &watch,
            "session.submit",
            "readOnly",
            json!({"sessionId":id,"message":"x"}),
        ),
        (
            &watch,
            "session.send",
            "readOnly",
            json!({"sessionId":id,"data":"QQ=="}),
        ),
        (
            &main,
            "session.send",
            "sent",
            json!({"sessionId":id,"data":"aG Vs!bG8"}),
        ),
        (
            &main,
            "session.submit",
            "submitted",
            json!({"sessionId":id,"message":"Standby."}),
        ),
    ] {
        assert_eq!(
            wire(dispatch(&reg, client, method, &params).await),
            want[field]
        );
        if matches!(field, "sent" | "submitted") {
            let n = usize::from(field == "submitted");
            for rx in [&mut m, &mut w] {
                assert_eq!(normalized_frame(receive(rx).await, root), want["pushes"][n]);
            }
        }
    }
    for client in [&main, &watch] {
        assert_eq!(
            wire(dispatch(&reg, client, "session.detach", &p).await),
            want["detached"]
        );
    }
    let previous = call(
        &reg,
        &other,
        "fleet.reattach",
        &json!({"detachIdentity":"user"}),
    )
    .await;
    assert_eq!(previous["record"]["id"], id);
    assert_eq!(previous["status"], "ready");
    let watched = call(&reg, &watch, "session.watch", &p).await;
    assert_eq!(watched["session"]["attachmentState"], "watched");
    assert_eq!(
        watched["data"],
        STANDARD.encode(live.snapshot(&id).unwrap())
    );
    let stop = json!({"schemaVersion":1,"action":"stop","mutationId":" stop ","reason":" End ","workerId":id});
    assert_eq!(
        normalized_frame(dispatch(&reg, &watch, LOCAL, &stop).await, root),
        want["stopped"]
    );
    assert_eq!(
        normalized_frame(receive(&mut w).await, root),
        want["pushes"][2]
    );
    assert!(m.try_recv().is_err());
    assert_eq!(
        call(&reg, &watch, LOCAL, &stop).await["status"],
        "already-terminal"
    );
    reg.sessions().unwrap().shutdown().await.unwrap();
    let mut events = rows(root, "events.jsonl");
    events.retain(|s| {
        ["session.attached", "session.detached", "session.input"]
            .iter()
            .any(|k| s.contains(k))
    });
    assert_eq!(json!(events), want["events"]);
    let mut prompts = rows(root, "threads/semantic-transcript.jsonl");
    prompts.retain(|s| s.contains("\"kind\":\"prompt\""));
    assert_eq!(json!(prompts), want["prompts"]);
    assert_eq!(json!(rows(root, "ui/fleet-detaches.jsonl")), want["detach"]);
    modes(root, &["events.jsonl", "ui", "ui/fleet-detaches.jsonl"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_releases_control_without_detach_history_and_fatal_bytes_precede_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = registry(tmp.path(), true);
    let (c, rx) = Connection::new();
    let (next, mut frames) = Connection::new();
    let id = start(tmp.path(), &reg, &c).await;
    let s = reg.runtime().unwrap().session(&id).unwrap();
    let p = json!({"sessionId":id,"detachIdentity":"operator"});
    call(&reg, &c, "session.attach", &p).await;
    assert!(s.lock().controller().is_some());
    drop(rx);
    wait(|| s.lock().controller().is_none()).await;
    assert!(!tmp.path().join("ui/fleet-detaches.jsonl").exists());
    call(&reg, &next, "session.watch", &p).await;
    call(&reg, &next, "session.attach", &p).await;
    assert_eq!(s.lock().watcher_count(), 0);
    let bytes = STANDARD.encode("API Error: 401 authentication_error\n");
    call(
        &reg,
        &next,
        "session.send",
        &json!({"sessionId":id,"data":bytes}),
    )
    .await;
    for frame in golden()["failure"].as_array().unwrap() {
        assert_eq!(
            normalized_frame(receive(&mut frames).await, tmp.path()),
            *frame
        );
    }
    assert!(s.lock().controller().is_none());
    reg.sessions().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn validation_and_buffer_decoding_use_typescript_wire_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = registry(tmp.path(), true);
    let (c, _rx) = Connection::new();
    let expected = golden();
    for row in expected["bad"].as_array().unwrap() {
        let frame = dispatch(&reg, &c, text(&row["method"]), &row["params"]).await;
        assert_eq!(wire(frame), row["frame"], "{}", row["method"]);
    }
    for pair in expected["decode"].as_array().unwrap() {
        assert_eq!(hex::encode(decode(text(&pair[0]))), pair[1]);
    }
    let shadow = registry(tmp.path(), false);
    for method in [
        "session.send",
        "session.submit",
        "session.attach",
        "session.watch",
        "session.detach",
        "modal.answers",
        LOCAL,
    ] {
        let frame = dispatch(&shadow, &c, method, &json!({})).await;
        assert!(wire(frame).contains("METHOD_NOT_FOUND"));
    }
    reg.sessions().unwrap().shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_command_adjust_replay_conflict_and_durable_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let want = golden();
    fs::create_dir(root.join("orchestration")).unwrap();
    fs::write(root.join(JOURNAL), text(&want["seed"])).unwrap();
    let reg = registry(root, true);
    let live = reg.runtime().unwrap();
    let s = live
        .insert(
            json!({"id":ID,"kind":"worker","executionState":"active"}),
            false,
        )
        .unwrap();
    let (c, mut rx) = Connection::new();
    call(
        &reg,
        &c,
        "local.worker.v1.subscribe",
        &json!({"schemaVersion":1}),
    )
    .await;
    for row in want["commands"].as_array().unwrap() {
        assert_eq!(
            wire(dispatch(&reg, &c, LOCAL, &row["params"]).await),
            row["frame"]
        );
    }
    let snapshot = call(
        &reg,
        &c,
        "local.worker.v1.snapshot",
        &json!({"schemaVersion":1}),
    )
    .await;
    assert_eq!(snapshot["cursor"], 5);
    assert!(matches!(
        receive(&mut rx).await,
        ServerFrame::LocalWorkerTelemetry { .. }
    ));
    let mut journal = rows(root, JOURNAL);
    journal.remove(0);
    assert_eq!(json!(journal), want["ledger"]);
    modes(root, &[JOURNAL, "orchestration"]);
    let cmd = &want["commands"][6]["params"];
    s.lock().record["executionState"] = "exited".into();
    assert!(wire(dispatch(&reg, &c, LOCAL, cmd).await).contains("WORKER_TERMINAL"));
    s.lock().record["kind"] = "orchestrator".into();
    assert!(wire(dispatch(&reg, &c, LOCAL, cmd).await).contains("NOT_A_WORKER"));
    live.remove(ID);
    assert!(wire(dispatch(&reg, &c, LOCAL, cmd).await).contains("WORKER_NOT_FOUND"));
    reg.sessions().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn sqlite_budget_retry_after_restart_checks_the_saved_request_and_result() {
    use crate::store::{coordination_write::sqlite::transition, files};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let want = golden();
    files::ensure_private_directory(root).unwrap();
    files::write_atomic_private_file(&root.join(JOURNAL), text(&want["seed"])).unwrap();
    transition(root, "activate").unwrap();
    let commands = want["commands"].as_array().unwrap();
    // Commit the first adjustment. Force the exact retry and conflicting
    // request to use the address recovered from durable history.
    for batch in [&commands[..1], &commands[1..]] {
        let reg = registry(root, true);
        let live = reg.runtime().unwrap();
        live.insert(
            json!({"id":ID,"kind":"worker","executionState":"active"}),
            false,
        )
        .unwrap();
        let (c, _rx) = Connection::new();
        for row in batch {
            assert_eq!(
                wire(dispatch(&reg, &c, LOCAL, &row["params"]).await),
                row["frame"]
            );
        }
        live.remove(ID);
        reg.sessions().unwrap().shutdown().await.unwrap();
    }
    transition(root, "downgrade").unwrap();
    let mut journal = rows(root, JOURNAL);
    journal.remove(0);
    assert_eq!(json!(journal), want["ledger"]);
}
