//! Regenerate fixtures with tests/oracles/rt-prov-a/generate.ts. Normalize
//! only the scratch directory and the two resolved Node module locations.
use super::*;
use claude::{ClaudeProviderAdapter, HeadlessOptions, settings, trust::ClaudeWorkspaceTrust};
use codex_adapter::{CodexProviderAdapter, RemoteLauncher};
use commands::{CodexOrchestratorHome, CommandFailure, CommandRequest, CommandRunner};
use models::{
    AntigravityModelProbe, CodexOrchestratorModelProbe, CursorModelProbe, OrchestratorModelProbe,
    ProviderModelProbe,
};
use parking_lot::Mutex;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{Arc, LazyLock},
};
use tempfile::tempdir;
#[path = "edge_cases.rs"]
mod edge_cases;

static GOLDEN: LazyLock<Value> = LazyLock::new(|| {
    jsjson::parse(include_str!("../../tests/oracles/rt-prov-a/expected.json")).unwrap()
});
fn strval<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap()
}
fn env(value: &Value) -> Environment {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().into()))
        .collect()
}
fn tree(dir: &Path) -> Vec<Value> {
    fn walk(root: &Path, dir: &Path, result: &mut Vec<Value>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let stat = fs::metadata(&path).unwrap();
            let mut item = json!({"path":path.strip_prefix(root).unwrap(),"mode":stat.permissions().mode()&0o777});
            if stat.is_file() {
                item["body"] = fs::read_to_string(&path).unwrap().into();
            }
            result.push(item);
            if stat.is_dir() {
                walk(root, &path, result);
            }
        }
    }
    let mut result = vec![];
    walk(dir, dir, &mut result);
    result.sort_by(|a, b| strval(a, "path").cmp(strval(b, "path")));
    result
}
fn check(actual: &impl Serialize, expected: &Value) {
    assert_eq!(
        String::from_utf8(jsjson::to_vec(actual).unwrap()).unwrap(),
        jsjson::stringify(expected).unwrap()
    );
}

type Calls = Arc<Mutex<Vec<Value>>>;
struct Fake {
    calls: Calls,
    output: std::result::Result<String, CommandFailure>,
    probe: bool,
}
impl CodexOrchestratorHome for Fake {
    fn directory(&self) -> &str {
        "/fixture/rc"
    }
    fn prepare(&self) -> Result<()> {
        self.calls.lock().push(if self.probe {
            json!("home")
        } else {
            json!(["home"])
        });
        Ok(())
    }
}
impl CommandRunner for Fake {
    fn run(&self, q: CommandRequest<'_>) -> std::result::Result<String, CommandFailure> {
        self.calls.lock().push(if self.probe {
            json!([q.executable,q.args,{"cwd":q.cwd,"env":q.env,"timeout":q.timeout_ms,"maxBuffer":q.max_buffer}])
        } else {
            assert_eq!((q.timeout_ms,q.max_buffer),(30000,1024*1024));
            json!(["command",q.executable,q.args,{"cwd":q.cwd,"env":q.env}])
        });
        self.output.clone()
    }
}
fn codex(root: &Path, fake: Arc<Fake>) -> CodexProviderAdapter {
    let calls = fake.calls.clone();
    CodexProviderAdapter {
        source: env(&GOLDEN["inputs"]["source"]),
        home: root.into(),
        sessions_directory: Some(root.join("sessions")),
        conversations_directory: None,
        native_session_id: None,
        mcp: None,
        runner: fake.clone(),
        remote: RemoteLauncher {
            path: "/fixture/remote-mcp-launch.ts".into(),
            node_path: "/fixture/node".into(),
            tsx: Some("/fixture/tsx.js".into()),
        },
        orchestrator_home: Some(fake),
        workspace_trust: None,
        read_instructions: Arc::new(move |cwd, env| {
            calls.lock().push(json!(["read",{"cwd":cwd,"env":env}]));
            Ok(Some("inherited".into()))
        }),
    }
}
fn claude(root: &Path, malformed: bool) -> ClaudeProviderAdapter {
    let input = &GOLDEN["inputs"];
    let mut adapter = ClaudeProviderAdapter::new(env(&input["source"]), root.into(), root.into());
    adapter.launch_files = SessionLaunchFiles(root.join("launch"));
    fs::create_dir_all(&adapter.launch_files.0).unwrap();
    let settings = root.join("settings.json");
    fs::write(
        &settings,
        if malformed {
            r#"{"voice":false,"voiceEnabled":true}"#
        } else {
            strval(input, "voice")
        },
    )
    .unwrap();
    adapter.operator_settings_path = Some(settings);
    fs::write(root.join(".claude.json"), strval(input, "operator")).unwrap();
    for (name, key) in [("worker", "workerList"), ("orchestrator", "orcList")] {
        fs::write(
            root.join(format!("{name}-mcp.json")),
            if malformed {
                r#"{"servers":["search",""]}"#
            } else {
                strval(input, key)
            },
        )
        .unwrap();
    }
    adapter
}

#[tokio::test]
async fn ts_launch_resume_specs_records_submit_and_files() {
    let input = &GOLDEN["inputs"];
    let prompt = strval(&GOLDEN, "prompt");
    for expected in GOLDEN["launches"].as_array().unwrap() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let test = &expected["input"];
        let mut session = test["session"].clone();
        let mode = if test["resume"] == true {
            Launch::Resume
        } else {
            Launch::Start(Some(prompt))
        };
        let mcp = (test["bare"] != true).then(|| CyberdeckMcpLaunch {
            node_path: strval(&input["mcp"], "nodePath").into(),
            cli_path: strval(&input["mcp"], "cliPath").into(),
        });
        let native = Some(strval(input, "nativeSessionId").into());
        let calls = Calls::default();
        let trace = calls.clone();
        let launch = root.join("launch");
        let trust: Arc<WorkspaceTrust> = Arc::new(move |cwd| {
            assert!(tree(&launch).is_empty());
            trace.lock().push(json!(["trust", cwd]));
            Ok(())
        });
        let (plan, adapter): (_, Box<dyn crate::runtime::ProviderSessionAdapter>) =
            if session["provider"] == "claude" {
                let mut a = claude(root, test["malformed"] == true);
                a.mcp = mcp;
                a.native_session_id = native;
                a.workspace_trust = Some(trust);
                if test["noHooks"] != true {
                    a.state_directory = Some(strval(input, "stateDirectory").into());
                }
                (a.plan(&mut session, mode).unwrap(), Box::new(a))
            } else {
                fs::create_dir(root.join("launch")).unwrap();
                let mut a = codex(
                    root,
                    Arc::new(Fake {
                        calls: calls.clone(),
                        probe: false,
                        output: Ok(r#"{"status":"connected"}"#.into()),
                    }),
                );
                a.native_session_id = native;
                a.mcp = mcp;
                a.workspace_trust = Some(trust);
                (a.plan(&mut session, mode).unwrap(), Box::new(a))
            };
        assert!(tree(&root.join("launch")).is_empty());
        assert_eq!(
            plan.files.len(),
            expected["files"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| v.get("body").is_some())
                .count()
        );
        plan.write_files().unwrap();
        check(&tree(&root.join("launch")), &expected["files"]);
        let normalize = |actual: Vec<u8>| {
            String::from_utf8(actual)
                .unwrap()
                .replace(root.to_str().unwrap(), "/fixture/root")
        };
        assert_eq!(
            normalize(jsjson::to_vec(&plan.spec).unwrap()),
            jsjson::stringify(&expected["spec"]).unwrap()
        );
        let record = resolved_launch_record(&plan.spec, mode, strval(input, "now"));
        assert_eq!(
            normalize(jsjson::to_vec(&record).unwrap()),
            jsjson::stringify(&expected["record"]).unwrap()
        );
        check(&*calls.lock(), &expected["calls"]);
        assert_eq!(session["codexActorMarker"] == true, expected["marker"]);
        assert_eq!(
            adapter.submit_input(prompt, &session).unwrap().as_ref(),
            strval(expected, "submit").as_bytes()
        );
        assert_eq!(
            adapter.submit_key().as_ref(),
            strval(expected, "key").as_bytes()
        );
        adapter.cleanup_launch(&session).await.unwrap();
        adapter.cleanup_launch(&session).await.unwrap();
        assert!(tree(&root.join("launch")).is_empty());
    }
}

#[test]
fn ts_refusals_precede_trust_and_writes() {
    let temp = tempdir().unwrap();
    let mut adapter = claude(temp.path(), false);
    adapter.workspace_trust = Some(Arc::new(|_| panic!("trust before launch validation")));
    for case in GOLDEN["errors"].as_array().unwrap() {
        for mode in [Launch::Start(None), Launch::Resume] {
            let err = adapter
                .plan(&mut case["session"].clone(), mode)
                .err()
                .unwrap();
            assert_eq!(err.code(), case["code"]);
            assert_eq!(err.to_string(), case["message"]);
        }
    }
}

#[test]
fn ts_trust_and_rebind_exact_files() {
    let input = &GOLDEN["inputs"];
    for case in GOLDEN["trustFiles"].as_array().unwrap() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        if let Some(text) = case["before"].as_str() {
            fs::write(&path, text).unwrap();
        }
        let trust = ClaudeWorkspaceTrust::new(path.clone());
        for _ in 0..2 {
            trust
                .trust_with("/link", |_| Ok(strval(input, "cwd").into()))
                .unwrap();
            check(&tree(dir.path()), &case["files"]);
        }
    }
    let dir = tempdir().unwrap();
    let expected = &GOLDEN["rebind"];
    for bad in [
        "{",
        "[]",
        r#"{"session_id":"a","transcript_path":"b","cwd":"c","source":"bad"}"#,
    ] {
        assert_eq!(
            settings::run_transcript_rebind(dir.path(), "id", bad, "now").unwrap(),
            json!({"recorded":false,"reason":"unreadable-payload"})
        );
    }
    assert!(tree(dir.path()).is_empty());
    check(
        &settings::run_transcript_rebind(
            dir.path(),
            strval(input, "id"),
            strval(expected, "payload"),
            strval(input, "now"),
        )
        .unwrap(),
        &expected["result"],
    );
    check(&tree(dir.path()), &expected["files"]);
}

#[test]
fn ts_probes_use_fake_commands_only() {
    let fake = Fake {
        calls: Calls::default(),
        probe: true,
        output: Ok(strval(&GOLDEN, "probeOutput").into()),
    };
    let codex = CodexOrchestratorModelProbe {
        runner: &fake,
        source: &env(&GOLDEN["inputs"]["source"]),
        home: Some(&fake),
    };
    let cursor = Fake {
        calls: Calls::default(),
        probe: true,
        output: Ok(strval(&GOLDEN, "labels").into()),
    };
    let probes = OrchestratorModelProbe {
        codex: &codex,
        cursor: &CursorModelProbe(&cursor),
        grok: &models::GrokModelProbe(&cursor),
        antigravity: &AntigravityModelProbe(&cursor),
    };
    assert!(probes.list("claude")["unavailable"].is_string());
    assert!(codex.list("cursor")["unavailable"].is_string());
    check(&probes.list("codex"), &GOLDEN["listing"]);
    check(&*fake.calls.lock(), &GOLDEN["probeCalls"]);
    check(&probes.list("cursor")["models"], &GOLDEN["models"]);
    check(&probes.list("antigravity")["models"], &GOLDEN["models"]);
    assert_eq!(cursor.calls.lock().len(), 2);
}

#[test]
fn ts_env_image_policy_and_headless() {
    let input = &GOLDEN["inputs"];
    for test in GOLDEN["environments"].as_array().unwrap() {
        let actual = environment::build_provider_child_environment(
            &env(&GOLDEN["env"]),
            strval(test, "provider"),
            strval(input, "cwd"),
            Terminal::Pipe,
            "worker",
            None,
            environment::Controls {
                platform: Some(strval(test, "platform")),
                ssh_auth_sock: Some("/grant"),
                codex_home: None,
                disable_updates: true,
                enable_tool_search: false,
            },
        );
        check(&actual, &test["env"]);
    }
    for test in GOLDEN["images"].as_array().unwrap() {
        let provider = strval(test, "provider");
        check(&images::provider_image_input(provider), &test["input"]);
        assert_eq!(images::image_input_refusal(provider, 2), test["refusal"]);
    }
    let dir = tempdir().unwrap();
    let prompt = strval(&GOLDEN, "prompt");
    let path = dir.path().join("skill.md");
    fs::write(&path, strval(&GOLDEN, "skill")).unwrap();
    let source = Environment::from([(
        "CYBERDECK_CAVEMAN_SKILL".into(),
        path.to_string_lossy().into_owned(),
    )]);
    let policy = worker::apply_worker_mode(prompt, Some("caveman"), &source, dir.path());
    assert_eq!(policy, GOLDEN["policy"]);
    assert_eq!(
        worker::apply_worker_mode(&policy, Some("caveman"), &source, dir.path()),
        policy
    );
    for i in 0..2 {
        let guidance = worker::add_worker_reporting_guidance(prompt, strval(input, "id"), i == 1);
        assert_eq!(guidance, GOLDEN["guidance"][i]);
        assert_eq!(
            worker::add_worker_reporting_guidance(&guidance, "other", false),
            guidance
        );
        let options = HeadlessOptions {
            source: env(&input["source"]),
            policy_source: Environment::new(),
            home: dir.path().into(),
            include_partial_messages: i == 1,
        };
        let test = &GOLDEN["headless"][i];
        check(
            &claude::build_headless_command(&test["job"], &options).unwrap(),
            &test["command"],
        );
    }
}
