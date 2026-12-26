use super::*;
use crate::{nvim, runtime::contract::CaptureWorkerTurns, tmux};
use futures::future::BoxFuture;

async fn open(root: &Path) -> MethodRegistry {
    open_with(root, None).await
}

async fn open_with(root: &Path, listing: Option<&'static str>) -> MethodRegistry {
    let paths = AppPaths {
        app_state_directory: root.into(),
        broker_socket_path: root.join("unused"),
    };
    let reg = writers::spawn(move || {
        if let Some(output) = listing {
            crate::methods::strigoi::Control::fixture_catalog(output);
        }
        nvim::NEXT_EDITOR.set(Some(Arc::new(Editor(paths.app_state_directory.clone()))));
        MethodRegistry::for_state_mode(&paths, None, true)
    })
    .await
    .unwrap()
    .unwrap();
    let live = reg.runtime().unwrap();
    for provider in ["codex", "claude"] {
        live.register_adapter(Arc::new(Shell(provider, "idle")));
    }
    reg
}

async fn start(reg: &MethodRegistry) {
    let feed = reg.feed.clone().unwrap();
    writers::spawn(move || {
        feed.start(tokio::runtime::Handle::current()).unwrap();
        feed.start_control().unwrap();
        feed.start_resident();
    })
    .await
    .unwrap();
}

async fn close(reg: MethodRegistry) {
    let feed = reg.feed.clone().unwrap();
    writers::spawn(move || feed.shutdown("shutdown"))
        .await
        .unwrap()
        .unwrap();
    let execution = reg.execution().unwrap();
    execution.executions.close_admission().await;
    reg.sessions().unwrap().shutdown().await.unwrap();
    execution.close().await;
}

struct Editor(std::path::PathBuf);
impl tmux::Executor for Editor {
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [&'a str],
        _: tmux::Mode,
    ) -> BoxFuture<'a, tmux::Output> {
        Box::pin(async move {
            if program == "git" {
                return tmux::Output::default();
            }
            assert_eq!(program, "nvim");
            assert_eq!(&args[..3], &["--server", "editor", "--remote-expr"]);
            let payload = args[3]
                .split_once("return module.refresh('")
                .unwrap()
                .1
                .split_once('\'')
                .unwrap()
                .0;
            let data = nvim::decode_nvim_payload(payload).unwrap();
            let log = self.0.join("refresh");
            let mut rows = tokio::fs::read_to_string(&log).await.unwrap_or_default();
            rows.push_str(&jsjson::stringify(&data).unwrap());
            rows.push('\n');
            tokio::fs::write(log, rows).await.unwrap();
            tmux::Output {
                status: Some(0),
                ..Default::default()
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writable_nvim_refreshes_live_and_already_terminal_workers_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let reg = open(root).await;
    start(&reg).await;
    let service = reg.nvim().unwrap();
    for (index, before) in [true, false].into_iter().enumerate() {
        let request = json!({"provider":"claude","cwd":root,"sandbox":"read-only","detached":true});
        let worker = call(&reg, "session.start", request).await.unwrap();
        let id = worker["id"].as_str().unwrap();
        let bind = |live| {
            call(
                &reg,
                "nvim.bind",
                json!({"sessionId":id,"live":live,"address":"editor"}),
            )
        };
        let expected = json!({"sessionId":id,"address":"editor","worktree":root});
        if before {
            assert_eq!(bind(true).await.unwrap(), expected);
            assert_eq!(service.binding(id), Some(expected.clone()));
        }
        call(&reg, "session.stopOne", json!({"sessionId":id}))
            .await
            .unwrap();
        if !before {
            assert_eq!(bind(true).await.unwrap(), expected);
        }
        assert_eq!(bind(false).await.unwrap(), expected);
        service.settled().await;
        assert!(service.binding(id).is_none());
        let rows = fs::read_to_string(root.join("refresh")).unwrap();
        assert_eq!(rows.lines().count(), index + 1);
        let last = jsjson::parse(rows.lines().last().unwrap()).unwrap();
        assert_eq!(last["session"], id);
        assert_eq!(last["live"], false);
        assert_eq!(last["worktree"], root.to_str().unwrap());
    }
    close(reg).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn writable_resident_launch_and_recovery_require_new_owned_incarnation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut previous = Value::Null;
    for incarnation in 1..=2 {
        let reg = open(root).await;
        if incarnation == 2 {
            let retained = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
            assert_eq!(retained["ownership"], "unknown");
            assert_eq!(retained["state"]["activeBinding"]["sessionId"], previous);
        }
        start(&reg).await;
        if incarnation == 1 {
            call(
                &reg,
                "strigoi.configure",
                json!({"provider":"codex","cwd":root,"model":"gpt-5.6-sol"}),
            )
            .await
            .unwrap();
        }
        let mut status = Value::Null;
        let ready = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                status = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
                if status["ownership"] == "owned"
                    && status["state"]["incarnation"] == incarnation
                    && status["readiness"] == "passive"
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let sessions = call(&reg, "session.list", json!({})).await.unwrap();
        close(reg).await;
        assert!(ready.is_ok(), "{status}");
        let state = &status["state"];
        let id = &state["activeBinding"]["sessionId"];
        assert_ne!(*id, previous);
        assert_eq!(id, &status["runtime"]["id"]);
        assert_eq!(state["activeGeneration"], status["runtime"]["generation"]);
        assert_eq!(sessions.as_array().unwrap().len(), incarnation);
        if incarnation == 2 {
            assert_eq!(state["transition"]["reason"], "runtime-recovery");
            assert_eq!(state["transition"]["predecessor"]["sessionId"], previous);
            assert!(state["transition"]["retirementConfirmedAt"].is_string());
        }
        previous = id.clone();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_fallback_preserves_binding_history_and_rejects_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let reg = open(root).await;
    let core = reg.sessions().unwrap();
    let id = "10000000-0000-4000-8000-000000000001";
    let input = CaptureWorkerTurns {
        session_id: id.into(),
        provider: "claude".into(),
        cwd: "/workspace".into(),
        created_at: "2026-12-16T00:00:00.000Z".into(),
        turn_number: 1,
        allow_fallback: Some(true),
        ..Default::default()
    };
    let read = || core.native_observation(&input).unwrap();
    let gold = jsjson::parse(include_str!(
        "../../../tests/oracles/fix-providers/expected.json"
    ))
    .unwrap();
    let check = |key: &str| {
        let batch = read();
        let data = batch.turns.iter().map(|t| &t.data).collect::<Vec<_>>();
        let row = json!({"status":batch.native_source_status, "reason":batch.native_source_reason,
            "allowed":batch.native_fallback_allowed,"data":data});
        assert_eq!(
            jsjson::stringify(&row).unwrap(),
            jsjson::stringify(&gold[key]).unwrap()
        );
    };
    check("missing");
    let path = root.join("projects/-workspace").join(format!("{id}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "{}\n").unwrap();
    assert_eq!(read().native_source_available, Some(true));
    fs::remove_file(&path).unwrap();
    check("afterBound");
    let dir = root.join("threads/claude-conversations");
    fs::create_dir_all(&dir).unwrap();
    let bind = |session: &str, cwd: &str| {
        let row = json!({"sessionId":session,"nativeSessionId":id,"transcriptPath":path,"cwd":cwd,
            "source":"startup","observedAt":input.created_at});
        fs::write(
            dir.join(format!("{session}.json")),
            jsjson::stringify(&row).unwrap(),
        )
        .unwrap();
    };
    bind(id, "/foreign");
    check("foreign");
    bind(id, "/workspace");
    bind("20000000-0000-4000-8000-000000000002", "/workspace");
    check("duplicate");
    close(reg).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn writable_discovered_models_gate_selection_and_launch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let listing = r#"{"models":[
        {"slug":"gpt-5.6-sol","visibility":"list","supported_reasoning_levels":[{"effort":"low"}]},
        {"slug":"fixture-new","visibility":"list","supported_reasoning_levels":[{"effort":"high"}]}
    ]}"#;
    let reg = open_with(root, Some(listing)).await;
    start(&reg).await;
    let initial = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
    for model in ["gpt-5.6-sol", "gpt-5.6-terra"] {
        let selection = json!({"provider":"codex","cwd":root,"model":model,"effort":"high"});
        let error = call(&reg, "strigoi.configure", selection)
            .await
            .unwrap_err();
        assert_eq!(error.code, "ORCHESTRATOR_SELECTION_UNSUPPORTED");
        assert_eq!(
            call(&reg, "strigoi.inspect", json!({})).await.unwrap(),
            initial
        );
    }
    let selection = json!({"provider":"codex","cwd":root,"model":"fixture-new","effort":"high"});
    let configured = call(&reg, "strigoi.configure", selection.clone())
        .await
        .unwrap();
    assert_eq!(configured["state"]["selection"], selection);
    eventually("discovered selection launches", async || {
        let status = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
        status["ownership"] == "owned"
            && status["runtime"]["model"] == "fixture-new"
            && status["runtime"]["effort"] == "high"
    })
    .await;
    close(reg).await;
}

#[path = "maintenance_tests.rs"]
mod maintenance_tests;
