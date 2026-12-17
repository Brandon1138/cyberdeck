use super::*;
use crate::store::jobs::Sources;
use claude::{
    dispatch::{ClaudeJobDispatchAdapter, Interpretation},
    stream::ClaudeStreamDecoder,
};
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, runtime::Handle, sync::mpsc, time::timeout};

#[test]
fn ts_stream_json_byte_splits_crlf_malformed_tail_and_limits() {
    let mut decoder = ClaudeStreamDecoder::default();
    let mut frames = vec![];
    for part in strval(&GOLDEN, "stream").as_bytes().chunks(1) {
        frames.extend(decoder.push(part).unwrap());
    }
    frames.extend(decoder.flush());
    assert!(decoder.flush().is_none());
    let frames: Vec<_> = frames
        .into_iter()
        .map(jsjson::Document::into_value)
        .collect();
    check(&frames, &GOLDEN["frames"]);
    assert!(
        decoder
            .push(&vec![b'x'; claude::stream::MAX_STREAM_BYTES + 1])
            .is_err()
    );
}

fn job_adapter(root: &Path, script: &'static str) -> ClaudeJobDispatchAdapter {
    let options = HeadlessOptions {
        source: env(&GOLDEN["inputs"]["source"]),
        policy_source: Environment::new(),
        home: root.into(),
        include_partial_messages: false,
    };
    let mut adapter = ClaudeJobDispatchAdapter::new(Handle::current(), options);
    adapter.sources = Sources::new(|| strval(&GOLDEN["inputs"], "now").into(), String::new);
    let cwd = root.to_owned();
    adapter.spawn = Arc::new(move |spec| {
        assert_eq!(spec.executable, "claude");
        Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .env_clear()
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    });
    adapter
}

#[tokio::test]
async fn ts_dispatch_accept_cancel_once_and_refuse_unverified_outcome() {
    for case in GOLDEN["dispatch"].as_array().unwrap() {
        let temp = tempdir().unwrap();
        let cancel = case.get("cancellation").is_some();
        let adapter = job_adapter(
            temp.path(),
            if cancel {
                "exec /bin/cat"
            } else {
                "printf '{}\\n'"
            },
        );
        let (send, mut receive) = mpsc::channel(2);
        let token = adapter.on_report(Arc::new(move |r| send.try_send(r.clone()).unwrap()));
        let mut req = case["envelope"].clone();
        check(&adapter.cancel_job(&req).unwrap(), &case["unknown"]);
        check(&adapter.dispatch_job(&req).unwrap(), &case["accepted"]);
        assert!(
            adapter
                .dispatch_job(&req)
                .unwrap_err()
                .to_string()
                .contains("already dispatched")
        );
        if cancel {
            req["reason"] = "stop".into();
            check(&adapter.cancel_job(&req).unwrap(), &case["cancellation"]);
        }
        let report = timeout(Duration::from_secs(10), receive.recv())
            .await
            .unwrap()
            .unwrap();
        check(&[report], &case["reports"]);
        check(&adapter.cancel_job(&req).unwrap(), &case["terminal"]);
        adapter.unsubscribe(token);
        assert!(receive.try_recv().is_err());
    }
}

#[tokio::test]
async fn dispatch_pipes_instruction_and_validates_interpreter_usage() {
    let temp = tempdir().unwrap();
    let mut adapter = job_adapter(
        temp.path(),
        r#"/bin/cat > input.txt; printf '{"value":2}\ntrue'; printf 'diagnostic' >&2; exit 7"#,
    );
    adapter.interpret = Arc::new(|outcome| {
        assert_eq!(outcome.exit_code, Some(7));
        assert_eq!(outcome.signal, None);
        assert_eq!(outcome.stderr, "diagnostic");
        assert_eq!(outcome.frames[0]["value"]["value"], 2);
        assert_eq!(outcome.frames[1]["value"], true);
        Interpretation {
            result: json!({"outcome":"completed","artifacts":[],"ignored":"x"}),
            usage: Some(json!({"inputTokens":2,"ignored":true})),
        }
    });
    let (send, mut receive) = mpsc::channel(1);
    adapter.on_report(Arc::new(move |report| {
        send.try_send(report.clone()).unwrap()
    }));
    let mut req = GOLDEN["dispatch"][0]["envelope"].clone();
    let model = req["request"]
        .as_object_mut()
        .unwrap()
        .shift_remove("model")
        .unwrap();
    assert_eq!(
        adapter.dispatch_job(&req).unwrap_err().code(),
        "CLAUDE_LAUNCH_REQUIRES_EXPLICIT_MODEL"
    );
    req["request"]["model"] = model;
    adapter.dispatch_job(&req).unwrap();
    let report = timeout(Duration::from_secs(10), receive.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report["usage"], json!({"schemaVersion":1,"inputTokens":2}));
    assert_eq!(
        report["result"],
        json!({"outcome":"completed","artifacts":[]})
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("input.txt")).unwrap(),
        GOLDEN["prompt"]
    );
}

#[test]
fn trust_invalid_config_refuses_and_concurrent_grants_are_serialized() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("operator.json");
    let trust = ClaudeWorkspaceTrust::new(path.clone());
    for invalid in [
        "{",
        "null",
        "[]",
        r#"{"projects":[]}"#,
        r#"{"projects":null}"#,
    ] {
        fs::write(&path, invalid).unwrap();
        let err = trust.trust_with("/a", |cwd| Ok(cwd.into())).unwrap_err();
        assert_eq!(err.code(), "CLAUDE_TRUST_CONFIG_INVALID");
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
    fs::write(&path, "{}").unwrap();
    std::thread::scope(|scope| {
        for cwd in ["/a/b", "/a/c", "/a/d"] {
            let trust = &trust;
            scope.spawn(move || trust.trust_with(cwd, |p| Ok(p.into())).unwrap());
        }
    });
    let settings = jsjson::parse(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(settings["projects"].as_object().unwrap().len(), 3);
    assert!(settings["projects"].get("/a").is_none());
    let mut adapter = claude(dir.path(), false);
    adapter.workspace_trust = Some(Arc::new(|_| Err(error("DENIED", "deny"))));
    let mut session = GOLDEN["launches"][4]["input"]["session"].clone();
    assert!(adapter.plan(&mut session, Launch::Resume).is_err());
    assert!(tree(&adapter.launch_files.0).is_empty());
}

#[test]
fn private_launch_files_repair_permissions_and_bound_cleanup() {
    let dir = tempdir().unwrap();
    let files = SessionLaunchFiles(dir.path().into());
    let path = files.write("id", "nested/payload", "first").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    files.write("id", "nested/payload", "a").unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "a");
    assert!(files.remove("..").is_err());
    assert!(files.write("id", "../bad", "bad").is_err());
    files.remove("id").unwrap();
    assert!(tree(dir.path()).is_empty());
}

fn fake(output: std::result::Result<String, CommandFailure>) -> Arc<Fake> {
    Arc::new(Fake {
        calls: Calls::default(),
        probe: false,
        output,
    })
}

#[test]
fn codex_exact_binding_and_complete_unique_bounded_developer_claims() {
    let dir = tempdir().unwrap();
    let mut adapter = codex(dir.path(), fake(Ok(String::new())));
    let mut session = GOLDEN["launches"][11]["input"]["session"].clone();
    let id = strval(&session, "id").to_owned();
    let other = "22222222-2222-4222-8222-222222222222";
    let day = dir.path().join("sessions/2026/12/15");
    fs::create_dir_all(&day).unwrap();
    let path = day.join("test.jsonl");
    let meta = jsjson::stringify(
        &json!({"type":"session_meta","payload":{"id":"exact","originator":"codex-tui",
        "timestamp":session["createdAt"],"cwd":session["cwd"]}}),
    )
    .unwrap();
    let claim = |id: &str| {
        jsjson::stringify(
            &json!({"type":"response_item","payload":{"type":"message","role":"developer",
        "content":[{"type":"input_text","text":format!("[cyberdeck-native-session:{id}]")}]}}),
        )
        .unwrap()
    };
    let line = claim(&id);
    for text in [
        format!("{meta}\n{line}"),
        format!("{meta}\n{}\n", line.replace("developer", "user")),
        format!("{meta}\n{line}\n{}\n", claim(other)),
    ] {
        fs::write(&path, text).unwrap();
        assert!(adapter.build_spec(&mut session, Launch::Resume).is_err());
    }
    let large = " ".repeat(65536);
    fs::write(&path, format!("{meta}\n{line}\n{large}")).unwrap();
    assert_eq!(
        adapter
            .build_spec(&mut session, Launch::Resume)
            .unwrap()
            .args
            .last()
            .unwrap(),
        "exact"
    );
    let conflict = day.join("conflict.jsonl");
    fs::write(&conflict, format!("{meta}\n{}\n", claim(other))).unwrap();
    assert!(adapter.build_spec(&mut session, Launch::Resume).is_err());
    fs::write(conflict, "").unwrap();
    fs::write(&path, format!("{meta}\n{large}\n{line}\n")).unwrap();
    assert!(adapter.build_spec(&mut session, Launch::Resume).is_err());
    let bindings = dir.path().join("bindings");
    fs::create_dir(&bindings).unwrap();
    adapter.conversations_directory = Some(bindings.clone());
    for (actor, ok) in [(&id[..], true), (other, false)] {
        let b = json!({"sessionId":actor,"nativeSessionId":"exact","cwd":session["cwd"],"transcriptPath":path});
        fs::write(
            bindings.join(format!("{actor}.json")),
            jsjson::stringify(&b).unwrap(),
        )
        .unwrap();
        assert_eq!(adapter.build_spec(&mut session, Launch::Resume).is_ok(), ok);
    }
}

#[test]
fn codex_remote_control_rejects_partially_connected_and_collapses_errors() {
    let dir = tempdir().unwrap();
    let mut session = GOLDEN["launches"][9]["input"]["session"].clone();
    for (output, detail) in [
        (
            Ok(r#"{"status":"waiting"}"#.into()),
            "connection is waiting",
        ),
        (Ok("null".into()), "connection is unknown"),
        (
            Err(CommandFailure {
                stderr: " \nfirst\n error ".into(),
                stdout: "second".into(),
                message: "ignored".into(),
            }),
            "first error",
        ),
    ] {
        let adapter = codex(dir.path(), fake(output));
        let err = adapter
            .plan(&mut session, Launch::Start(None))
            .err()
            .unwrap();
        assert_eq!(err.code(), "CODEX_REMOTE_CONTROL_UNAVAILABLE");
        assert!(err.to_string().contains(detail));
    }
    let adapter = codex(dir.path(), fake(Ok(String::new())));
    assert_eq!(
        adapter.submit_input("a"),
        adapter.submit_input("\x1b[200~a\x1b[201~")
    );
}

#[test]
fn record_caps_redacts_and_splits_utf16() {
    let mut args = vec!["x".into(); 257];
    args[0] = "sensitive".into();
    args[1] = format!("{}🐈", "a".repeat(4095));
    let spec = ProviderLaunchSpec {
        executable: "demo".into(),
        args,
        cwd: "/test".into(),
        env: Environment::from([
            ("CYBERDECK_SCOUT_REPORT_PATH".into(), "a".repeat(300)),
            ("SECRET".into(), "secret".into()),
        ]),
        transport: Some(Terminal::Pipe),
        sensitive_arg_indexes: vec![0],
    };
    let record = resolved_launch_record(&spec, Launch::Start(None), "now");
    assert_eq!(record["args"].as_array().unwrap().len(), 256);
    assert_eq!(record["args"][0], "[REDACTED_PROVIDER_PROMPT]");
    assert_eq!(record["inheritedEnvCount"], 1);
    assert_eq!(record["truncated"], true);
    assert_eq!(
        record["cyberdeckEnv"]["CYBERDECK_SCOUT_REPORT_PATH"]
            .as_str()
            .unwrap()
            .len(),
        256
    );
    let body = jsjson::stringify(&record).unwrap();
    assert!(body.contains("\\ud83d"));
    assert!(!body.contains("SECRET"));
}

#[test]
fn refresh_voice_and_allowlist_on_resume_without_importing_user_settings() {
    let dir = tempdir().unwrap();
    let mut adapter = claude(dir.path(), false);
    adapter.mcp = Some(CyberdeckMcpLaunch {
        node_path: "/node".into(),
        cli_path: "/cli.js".into(),
    });
    let mut session = GOLDEN["launches"][4]["input"]["session"].clone();
    let initial = adapter.plan(&mut session, Launch::Start(None)).unwrap();
    initial.write_files().unwrap();
    let files = dir.path().join("launch").join(strval(&session, "id"));
    let settings = files.join("launch-settings.json");
    let config = files.join("mcp-config.json");
    let before = fs::read_to_string(&settings).unwrap();
    assert!(before.contains("voiceEnabled") && !before.contains("proxy"));
    assert!(fs::read_to_string(&config).unwrap().contains("search"));
    fs::write(
        dir.path().join("settings.json"),
        r#"{"voiceEnabled":false,"permissions":{}}"#,
    )
    .unwrap();
    for invalid in ["{", "[]", "false", r#"{"mcpServers":"unexpected"}"#] {
        fs::write(dir.path().join(".claude.json"), invalid).unwrap();
        adapter
            .plan(&mut session, Launch::Resume)
            .unwrap()
            .write_files()
            .unwrap();
        let body = jsjson::parse(&fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(body["mcpServers"].as_object().unwrap().len(), 1);
        assert_eq!(body["mcpServers"]["cyberdeck"]["command"], "/node");
        assert_eq!(
            fs::read_to_string(&settings).unwrap(),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.anthropic.com"},"voiceEnabled":false}"#
        );
    }
}

#[test]
fn first_party_probe_does_not_fall_back_to_worker_routing() {
    for (outcome, reason) in [
        (Ok("invalid".into()), "printed no recognizable model ids"),
        (Err("timeout".to_string().into()), "failed: timeout"),
    ] {
        let runner = Fake {
            calls: Calls::default(),
            probe: true,
            output: outcome,
        };
        let mut source = env(&GOLDEN["inputs"]["source"]);
        source.shift_remove("CODEX_HOME");
        let probe = CodexOrchestratorModelProbe {
            runner: &runner,
            source: &source,
            home: Some(&runner),
        };
        assert_eq!(
            probe.list("codex")["unavailable"],
            format!("First-party Codex model discovery {reason}")
        );
        check(&*runner.calls.lock(), &GOLDEN["probeCalls"]);
    }
}
