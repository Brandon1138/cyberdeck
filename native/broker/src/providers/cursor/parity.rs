use super::super::{
    Environment, Result,
    antigravity::{dispatch_adapter::Antigravity, text_output::AntigravityTextCollector},
    fixture::*,
};
use super::{
    dispatch_adapter::*, input::ProviderSessionTerminal, stream_codec::CursorStreamDecoder, *,
};
use crate::jsjson;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::Arc,
    time::Duration,
};
use tokio::{process::Command, sync::mpsc, time::timeout};

fn adapter(f: &Fixture) -> CursorProviderAdapter {
    CursorProviderAdapter {
        source: f.source(),
        directory: f.input("directory").into(),
        mcp: Some(f.mcp()),
        state_directory: Some(f.input("stateDirectory").into()),
        timing: Default::default(),
        input_commit_delay: None,
    }
}
#[tokio::test]
async fn launch_resume_plugin_permissions_and_notice_cleanup() {
    let f = Fixture::new();
    let adapter = adapter(&f);
    for i in 0..6 {
        let row = f.get(&format!("cursor{i}"));
        let mut s = row["session"].clone();
        compare(
            adapter.build_launch_spec(&s, Some(f.input("prompt"))),
            &row["plan"],
        );
        compare(adapter.build_resume_spec(&s), &row["resume"]);
        assert_eq!(adapter.defer_initial_prompt(&s), row["defer"]);
        s["launchRecord"] = json!({"args":[f.input("id")]});
        compare(adapter.build_resume_spec(&s), &row["bound"]);
    }
    let job = f.get("jobcursor");
    compare(
        commands::build_headless_command(&job["job"], &f.source(), true),
        &job["plan"],
    );
    for (name, row) in [("host", "cursor0"), ("worker", "cursor1")] {
        let s = &f.get(row)["session"];
        let spec = adapter.build_launch_spec(s, None).unwrap();
        adapter.prepare_launch(s, &spec).await.unwrap();
        f.tree(name, &adapter.directory);
    }
    for _ in 0..2 {
        adapter
            .cleanup_launch(&f.get("cursor0")["session"])
            .await
            .unwrap();
    }
    assert!(fs::read_dir(&adapter.directory).unwrap().next().is_none());
    assert!(adapter.cleanup_launch(&json!({"id":".."})).await.is_err());
}

#[tokio::test]
async fn scout_isolation_uses_both_stores_and_never_mutates_sources() {
    let f = Fixture::new();
    let adapter = adapter(&f);
    let s = &f.get("cursor5")["session"];
    let mut spec = adapter.build_launch_spec(s, Some("prompt")).unwrap();
    let inputs = f.get("isolationInputs");
    let user = f.root.join("home/.cursor/mcp.json");
    let project = f.cwd().join(".cursor/mcp.json");
    seed(&user, inputs["user"].as_str().unwrap());
    seed(&project, inputs["project"].as_str().unwrap());
    let fake = f.root.join("mock-scout");
    seed(&fake, inputs["mock"].as_str().unwrap());
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    spec.executable = fake.to_string_lossy().into_owned();
    adapter.prepare_launch(s, &spec).await.unwrap();
    adapter.cleanup_launch(s).await.unwrap();
    f.tree("isolated", &f.root.join("scout"));
    assert_eq!(fs::read_to_string(user).unwrap(), inputs["user"]);
    assert_eq!(fs::read_to_string(&project).unwrap(), inputs["project"]);
    fs::write(&project, "{}").unwrap();
    let err = adapter.prepare_launch(s, &spec).await.unwrap_err();
    assert_eq!(err.code, Some("PROVIDER_MCP_ISOLATION_FAILED"));
    assert!(err.message.ends_with(&format!(
        "Invalid MCP configuration at {}",
        project.display()
    )));
}
struct Terminal {
    bytes: Vec<u8>,
    script: VecDeque<String>,
    events: Vec<Value>,
}
impl ProviderSessionTerminal for Terminal {
    fn snapshot(&self) -> &[u8] {
        &self.bytes
    }
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.events.push(std::str::from_utf8(bytes).unwrap().into());
        Ok(())
    }
    async fn wait(&mut self, duration: Duration) -> Result<()> {
        self.events.push((duration.as_millis() as u64).into());
        if let Some(frame) = self.script.pop_front() {
            self.bytes.extend_from_slice(frame.as_bytes());
        }
        assert!(self.events.len() < 30, "unexpected wait");
        Ok(())
    }
}
#[tokio::test]
async fn permission_readback_then_paced_instructions() {
    let f = Fixture::new();
    let mut adapter = adapter(&f);
    for row in f.rows.iter().filter(|v| v["name"] == "input") {
        let mut script = row["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect::<VecDeque<_>>();
        let mut terminal = Terminal {
            bytes: script.pop_front().unwrap().into_bytes(),
            script,
            events: vec![],
        };
        let result = adapter
            .initialize_session(&f.get("cursor0")["session"], &mut terminal)
            .await;
        assert_eq!(json!(terminal.events), row["events"]);
        assert_eq!(result.err().map(error).unwrap_or_default(), row["failure"]);
    }
    assert!(run_everything::input_ready(
        "\x1b[32m→\x1b[3CPlan, search, build anything\r\n".as_bytes()
    ));
    assert!(!run_everything::input_ready(
        b"\x1b]0;Cursor is waiting for you\x07"
    ));
    assert_eq!(
        run_everything::run_everything_state(
            b"/run-everything currently enabled /run-everything currently disabled"
        ),
        Some(false)
    );
    assert_eq!(
        run_everything::run_everything_state(
            format!("/run-everything{}currently enabled", ".".repeat(241)).as_bytes()
        ),
        None
    );
    let mut t = Terminal {
        bytes: b"Add a follow-up".to_vec(),
        script: Default::default(),
        events: vec![],
    };
    adapter.timing.timeout = Duration::ZERO;
    let err = adapter
        .initialize_session(&f.get("cursor0")["session"], &mut t)
        .await
        .unwrap_err();
    assert_eq!(err.code, Some("PROVIDER_PERMISSION_MODE_NOT_APPLIED"));
    assert_eq!(json!(t.events), json!(["/run-everything\r", "\x1b", 50]));
    t.events.clear();
    adapter
        .initialize_session(&f.get("cursor4")["session"], &mut t)
        .await
        .unwrap();
    assert!(t.events.is_empty());
}

#[test]
fn utf8_codec_and_bounded_collector() {
    let f = Fixture::new();
    let input = f.get("codec");
    let mut decoder = CursorStreamDecoder::default();
    let mut frames = vec![];
    for chunk in input["bytes"].as_str().unwrap().as_bytes().chunks(1) {
        frames.extend(decoder.push(chunk).unwrap());
    }
    frames.extend(decoder.flush());
    let values = frames.iter().map(|v| v.to_value()).collect::<Vec<_>>();
    assert_eq!(json!(values), input["frames"]);
    let mut collector = AntigravityTextCollector::new(Some(4)).unwrap();
    for b in "🧪".as_bytes() {
        collector.push(&[*b]).unwrap();
    }
    assert_eq!(collector.text().unwrap(), "🧪");
    assert!(collector.push(b"x").is_err());
    let mut collector = AntigravityTextCollector::new(None).unwrap();
    collector.push(&[0xff]).unwrap();
    assert!(
        collector
            .text()
            .unwrap_err()
            .message
            .contains("malformed UTF-8")
    );
}

#[test]
fn workspace_bytes_mode_and_link_target() {
    let f = Fixture::new();
    seed(&f.cwd().join("a"), "bytes\n");
    symlink("a", f.cwd().join("z")).unwrap();
    let hash = || {
        workspace_state::fingerprint(f.cwd(), "abc\n", "?? a\0?? z\0", "diff\n", "z\0a\0").unwrap()
    };
    // Darwin and Linux assign different default symlink modes.
    if cfg!(target_os = "macos") {
        assert_eq!(hash(), f.get("fingerprint")["hash"]);
    }
    let old = hash();
    fs::write(f.cwd().join("a"), "other\n").unwrap();
    assert_ne!(hash(), old);
    assert!(workspace_state::fingerprint(f.cwd(), "", "", "", "../x\0").is_err());
}

fn options<P: DispatchProvider>(script: &'static str) -> DispatchOptions<P> {
    DispatchOptions {
        command: Arc::new(move |_| {
            let mut cmd = Command::new("/bin/sh");
            cmd.env_clear().args(["-c", script]);
            cmd
        }),
        source: Environment::new(),
        clock: clock(),
        ..DispatchOptions::default()
    }
}
fn subscribe<P: DispatchProvider>(adapter: &JobDispatchAdapter<P>) -> mpsc::Receiver<Value> {
    let (tx, rx) = mpsc::channel(2);
    let _unsubscribe = adapter.on_report(Arc::new(move |value| {
        tx.try_send(value.clone()).unwrap();
    }));
    rx
}
async fn receive(rx: &mut mpsc::Receiver<Value>) -> Value {
    timeout(Duration::from_secs(8), rx.recv())
        .await
        .unwrap()
        .unwrap()
}
async fn dispatch<P: DispatchProvider>(row: &Value) {
    let args = ["stdout", "stderr"].map(|k| row[k].as_str().unwrap().to_string());
    let code = row["code"].as_i64().unwrap().to_string();
    let mut opts = options::<P>("exit 1");
    opts.command = Arc::new(move |_| {
        let mut cmd = Command::new("/bin/sh");
        cmd.env_clear()
            .args([
                "-c",
                r#"printf '%s' "$1"; printf '%s' "$2" >&2; exit "$3""#,
                "mock",
            ])
            .args(&args)
            .arg(&code);
        cmd
    });
    let adapter = JobDispatchAdapter::new(opts).unwrap();
    let mut reports = subscribe(&adapter);
    let req = &row["request"];
    assert_eq!(adapter.dispatch(req).await.unwrap(), row["accepted"]);
    assert!(
        adapter
            .dispatch(req)
            .await
            .unwrap_err()
            .message
            .contains("already dispatched")
    );
    let report = receive(&mut reports).await;
    assert_eq!(
        jsjson::stringify(&report).unwrap(),
        jsjson::stringify(&row["report"]).unwrap()
    );
    assert_eq!(adapter.active_job_count(), 0);
    assert_eq!(
        adapter.cancel(req["jobId"].as_str().unwrap(), None)["code"],
        "JOB_ALREADY_TERMINAL"
    );
    assert_eq!(adapter.cancel("new", None)["code"], "JOB_NOT_FOUND");
    assert!(reports.try_recv().is_err());
}

#[tokio::test]
async fn dispatch_uses_fake_pipes_and_matches_ts_reports() {
    let f = Fixture::new();
    for row in f.rows.iter().filter(|v| v["name"] == "report") {
        if row["request"]["request"]["provider"] == "cursor" {
            dispatch::<Cursor>(row).await;
        } else {
            dispatch::<Antigravity>(row).await;
        }
    }
}

#[tokio::test]
async fn cancellation_timeout_and_rejected_output() {
    let f = Fixture::new();
    let req = &f.get("report")["request"];
    let mut req = req.clone();
    req["request"]["provider"] = "antigravity".into();
    for cancel in [true, false] {
        let mut opts = options::<Antigravity>("exec /bin/sleep 5");
        if !cancel {
            opts.timeout_ms = Some(20.0);
        }
        let adapter = JobDispatchAdapter::new(opts).unwrap();
        let mut rx = subscribe(&adapter);
        adapter.dispatch(&req).await.unwrap();
        if cancel {
            let id = req["jobId"].as_str().unwrap();
            assert_eq!(adapter.cancel(id, Some("stop"))["accepted"], true);
            adapter.cancel(id, Some("changed"));
        }
        let expected = if cancel {
            json!({"outcome":"cancelled","reason":"stop"})
        } else {
            json!({"outcome":"timedOut"})
        };
        assert_eq!(receive(&mut rx).await["result"], expected);
    }
    for (script, why) in [
        ("printf abc", "stdout rejected"),
        ("printf abc >&2", "stderr rejected"),
        ("printf '\\377'", "malformed UTF-8"),
    ] {
        let mut opts = options::<Antigravity>(script);
        opts.max_output_bytes = Some(2);
        let adapter = JobDispatchAdapter::new(opts).unwrap();
        let mut rx = subscribe(&adapter);
        adapter.dispatch(&req).await.unwrap();
        let report = receive(&mut rx).await;
        assert!(
            report["result"]["error"]["message"]
                .as_str()
                .unwrap()
                .contains(why)
        );
    }
}
