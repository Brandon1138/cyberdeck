use super::*;
use crate::tmux::*;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    os::unix::fs::PermissionsExt,
    sync::{Arc, LazyLock},
};

static GOLD: LazyLock<Value> = LazyLock::new(|| {
    jsjson::parse(include_str!("../../tests/oracles/rt-edges/expected.json")).unwrap()
});
const ID: &str = "11111111-1111-4111-8111-111111111111";
const CWD: &str = "/trees/仓库";
const CLI: &str = "/test/cli's $file";
struct Fake {
    steps: Mutex<VecDeque<Value>>,
    calls: Mutex<Vec<Value>>,
}
impl Fake {
    fn new(keys: &[&str]) -> Self {
        let steps = keys
            .iter()
            .flat_map(|key| GOLD[*key].as_array().unwrap().iter().cloned())
            .collect();
        Self {
            steps: Mutex::new(steps),
            calls: Mutex::default(),
        }
    }
    fn finish(&self) {
        assert_eq!(self.steps.lock().len(), 0, "unconsumed steps");
        for call in &*self.calls.lock() {
            assert_eq!(call["actual"], call["expected"])
        }
    }
}
impl Executor for Fake {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: &'a [&'a str],
        mode: Mode,
    ) -> BoxFuture<'a, Output> {
        Box::pin(async move {
            let mode = match mode {
                Mode::Capture => "capture",
                Mode::Ignore => "ignore",
                Mode::Inherit => "inherit",
                Mode::TrustedGit => "trustedGit",
            };
            let mut steps = self.steps.lock();
            // The pairs of independent Git commands can be scheduled in either order.
            let i = if command == "git" {
                steps
                    .iter()
                    .position(|v| {
                        v["program"] == "git" && v["args"][5] == args[5] && v["args"][6] == args[6]
                    })
                    .unwrap()
            } else {
                0
            };
            let expected = steps
                .remove(i)
                .unwrap_or_else(|| panic!("unexpected {command} {args:?}"));
            let actual = json!({"program":command,"args":args,"mode":mode,"status":expected["status"],"stdout":expected["stdout"]});
            self.calls
                .lock()
                .push(json!({"actual":actual,"expected":expected}));
            Output {
                status: expected["status"].as_i64().map(|n| n as i32),
                stdout: expected["stdout"].as_str().unwrap().into(),
                ..Default::default()
            }
        })
    }
}
fn check(host: bool) -> CockpitPreflight {
    CockpitPreflight {
        tmux_version: "3".into(),
        inside_tmux: true,
        host_pane_id: host.then(|| "%1".into()),
    }
}
fn cockpit() -> Cockpit<'static> {
    Cockpit {
        node_path: "/test/node",
        cli_path: CLI,
        cwd: CWD,
        orchestrator_session_id: ID,
    }
}
#[tokio::test]
async fn cockpit_managed_and_in_place_argv_and_rollback() {
    let fake = Fake::new(&["managed"]);
    let pre = preflight_cockpit(&fake, Some(false), None).await.unwrap();
    launch_cockpit(&fake, cockpit(), Some(pre)).await.unwrap();
    detach_cockpit(&fake, false).await;
    let panes = inspect_cockpit_panes(&fake).await;
    assert_eq!(panes[0].command, GOLD["inspected"][0]["command"]);
    fake.finish();

    let fake = Fake::new(&["host"]);
    let pre = preflight_cockpit(&fake, Some(true), None).await.unwrap();
    launch_cockpit(&fake, cockpit(), Some(pre)).await.unwrap();
    launch_cockpit(&fake, cockpit(), Some(check(true)))
        .await
        .unwrap();
    fake.finish();
    let fake = Fake::new(&["rollback"]);
    let error = launch_cockpit(&fake, cockpit(), Some(check(false)))
        .await
        .unwrap_err();
    assert_eq!(error.message, GOLD["rollbackError"]);
    fake.finish();
}
struct Popup(&'static str, Mutex<Option<String>>);
impl Executor for Popup {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: &'a [&'a str],
        mode: Mode,
    ) -> BoxFuture<'a, Output> {
        Box::pin(async move {
            let expected = &GOLD[self.0];
            assert_eq!(expected["program"], command);
            assert_eq!(mode, Mode::Inherit);
            let mut actual = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            if let Some(path) = args
                .iter()
                .find_map(|s| s.strip_prefix("CYBERDECK_SHELL_CWD="))
            {
                let dir = path.strip_suffix("/final-cwd").unwrap();
                let hook = Path::new(dir).join(if self.0 == "bash" {
                    "bash-init"
                } else {
                    ".zshenv"
                });
                for (p, mode) in [(dir, 0o700), (path, 0o600), (hook.to_str().unwrap(), 0o600)] {
                    assert_eq!(
                        std::fs::metadata(p).unwrap().permissions().mode() & 0o777,
                        mode
                    )
                }
                assert_eq!(std::fs::read_to_string(hook).unwrap(), expected["hook"]);
                for arg in &mut actual {
                    *arg = arg.replace(dir, "<tmp>")
                }
                std::fs::write(path, "/").unwrap();
                *self.1.lock() = Some(dir.into());
            }
            assert_eq!(json!(actual), expected["args"]);
            Output {
                status: Some(3),
                ..Default::default()
            }
        })
    }
}
#[tokio::test]
async fn popup_argv_and_hook_files_are_exact_and_private() {
    for name in ["zsh", "bash", "fish"] {
        let popup = Popup(name, Mutex::default());
        let shell = format!("/test/{name}");
        let result = open_interactive_shell(
            &popup,
            "/",
            ShellOptions {
                node_path: "/test/node",
                shell: Some(&shell),
                inside_tmux: Some(true),
                zdotdir: Some("/my dot"),
                home: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.as_deref(), (name != "fish").then_some("/"));
        if let Some(dir) = popup.1.lock().as_ref() {
            assert!(!Path::new(dir).exists())
        }
    }
}
#[tokio::test]
async fn layout_hooks_quote_argv_and_refuse_stale_fingerprints() {
    let fake = Fake::new(&["hooks", "hookExit"]);
    let hooks = FleetNvimLayoutHooks {
        exec: &fake,
        node_path: "/test/node",
        cli_path: CLI,
        hook_path: Some("/test:/a b"),
        fleet_pid: 42,
    };
    hooks.install(&check(true), &[ID.into()]).await.unwrap();
    hooks.remove(&check(true)).await.unwrap();
    assert_eq!(
        rebalance_nvim_layout_from_hook(&fake, "@8", CLI)
            .await
            .unwrap()
            .state,
        "fleet-orc"
    );
    fake.finish();
    let stale = Fake::new(&["hookExit"]);
    stale.steps.lock()[2]["stdout"] = "different".into();
    assert!(
        rebalance_nvim_layout_from_hook(&stale, "@8", CLI)
            .await
            .is_none()
    );
    assert_eq!(stale.calls.lock().len(), 3);
    for command in [
        format!("cli attach {ID}; other"),
        format!("cli attach {ID} extra"),
        "cli attach x".into(),
    ] {
        assert!(!starts_this_cli_attach(&command, "cli").await)
    }
}
fn session() -> Value {
    json!({"id":ID,"cwd":CWD,"executionState":"starting","name":" 测试 "})
}
#[tokio::test]
async fn open_and_checkout_match_ts_payload_and_argv() {
    let ids = [ID.into()];
    let mut opt = NvimOpenOptions {
        uid: 99,
        socket_exists: Some(&|_| true),
        worktree_exists: Some(&|_| true),
        layout: Some(&ids),
        ..NvimOpenOptions::new("%1")
    };
    let fake = Fake::new(&["open", "git"]);
    let result = open_worktree_in_nvim(&fake, &opt, &session())
        .await
        .unwrap();
    assert_eq!(result, GOLD["opened"]);
    fake.finish();
    opt.layout = None;
    opt.socket_exists = Some(&|_| panic!("existing nvim must not be probed"));
    let fake = Fake::new(&["checkoutCalls", "git"]);
    assert_eq!(
        open_checkout_in_nvim(&fake, &opt, CWD, &[session()])
            .await
            .unwrap(),
        GOLD["checkout"]
    );
    fake.finish();
    opt.worktree_exists = Some(&|_| false);
    assert_eq!(
        open_worktree_in_nvim(&fake, &opt, &session())
            .await
            .unwrap_err()
            .code,
        Some("WORKTREE_MISSING")
    );
    assert!(!is_checkout_occupied("/trees", &[session()]));
}
#[test]
fn lua_protocol_and_pane_namespace() {
    let lua = include_str!("../../../../contrib/nvim/lua/cyberdeck/init.lua");
    assert!(lua.contains(&format!("M.protocol_version = {NVIM_PROTOCOL_VERSION}\n")));
    assert!(lua.contains(&format!(
        "local SOCKET_PREFIX = \"{NVIM_SOCKET_DIRECTORY_PREFIX}\""
    )));
    assert_eq!(
        nvim_server_address(" %045 ", 99).unwrap(),
        "/tmp/cyberdeck-nvim-99/pane-045.sock"
    );
    assert_eq!(
        nvim_server_address("%3/..", 99).unwrap_err().code,
        Some("INVALID_PANE_ID")
    );
    let request = jsjson::parse(r#"{"worktree":"/a\ud800"}"#).unwrap();
    let decoded = decode_nvim_payload(&encode_nvim_payload(&request).unwrap()).unwrap();
    assert_eq!(decoded["worktree"], request["worktree"]);
    assert_eq!(decoded["protocolVersion"], NVIM_PROTOCOL_VERSION);
}
#[tokio::test]
async fn spawn_timeout_and_not_serving_are_distinct() {
    let fake = Fake::new(&["open"]);
    let opt = NvimOpenOptions {
        timeout_ms: 0,
        socket_exists: Some(&|_| false),
        ..NvimOpenOptions::new("%1")
    };
    let err = discover_nvim_pane(&fake, &opt).await.err().unwrap();
    assert_eq!(err.code, Some("NVIM_SPAWN_NOT_SERVING"));
    assert_eq!(fake.calls.lock().len(), 4);
    for (status, code) in [(0, "NVIM_REQUEST_REJECTED"), (1, "NVIM_NOT_SERVING")] {
        let fake = Fake::new(&["refresh"]);
        fake.steps.lock()[0]["status"] = status.into();
        fake.steps.lock()[0]["stdout"] = "error: old module".into();
        assert_eq!(
            call_nvim(&fake, "nvim", "/test", EntryPoint::Open, &json!({}))
                .await
                .unwrap_err()
                .code,
            Some(code)
        )
    }
}
#[tokio::test]
async fn baseline_and_truncation() {
    let fake = Fake::new(&["git"]);
    fake.steps.lock()[3]["stdout"] = "abc".into();
    fake.steps.lock()[5]["stdout"] = (0..600)
        .rev()
        .map(|i| format!("{i:03}\0"))
        .collect::<String>()
        .into();
    let set = worktree_changes(&fake, CWD).await.unwrap();
    assert_eq!(set.baseline["kind"], "uncommitted");
    assert_eq!(set.changes.len(), 500);
    assert_eq!(set.dropped, 103);
    assert_eq!(set.changes.last().unwrap().path, "496");

    let fake = Fake::new(&["git"]);
    fake.steps.lock()[1]["status"] = 1.into();
    let set = worktree_changes(&fake, CWD).await.unwrap();
    assert_eq!(set.baseline["kind"], "none");
    assert_eq!(set.changes.len(), 4);
    assert_eq!(fake.calls.lock().len(), 3);
}

#[derive(Default)]
struct Sessions {
    record: Mutex<Value>,
    listener: Arc<Mutex<Option<Listener>>>,
}
impl SessionLookupPort for Sessions {
    fn get(&self, _: &str) -> Result<Value> {
        let r = self.record.lock();
        if r.is_null() {
            return Err(Error::new("SESSION_NOT_FOUND", "gone"));
        }
        Ok(r.clone())
    }
    fn on_session_update(&self, listener: Listener) -> Unsubscribe {
        let inner = self.listener.clone();
        assert!(inner.lock().replace(listener).is_none());
        Box::new(move || {
            inner.lock().take();
        })
    }
}
#[tokio::test]
async fn binding_on_terminal_or_open_race_is_one_serial_refresh() {
    for race in [false, true] {
        let fake = Arc::new(Fake::new(&["git", "refresh"]));
        let sessions = Arc::new(Sessions::default());
        *sessions.record.lock() = session();
        let service = NvimBindingService::new(
            sessions.clone(),
            fake.clone(),
            tokio::runtime::Handle::current(),
        );
        service.start();
        service.start();
        let mut params =
            json!({"sessionId":ID,"address":" /tmp/cyberdeck-nvim-99/pane-3.sock ","live":true});
        if race {
            sessions.record.lock()["executionState"] = "exited".into()
        }
        assert_eq!(service.bind(&params).await.unwrap(), GOLD["binding"]);
        if !race {
            service.settled().await;
            assert!(service.binding(ID).is_some());
            sessions.record.lock()["executionState"] = "exited".into();
        }
        let listener = sessions.listener.lock().clone().unwrap();
        listener(ID);
        listener(ID);
        service.settled().await;
        assert!(service.binding(ID).is_none());
        params["live"] = false.into();
        service.bind(&params).await.unwrap();
        service.settled().await;
        service.stop();
        assert!(sessions.listener.lock().is_none());
        fake.finish();
    }
}

#[tokio::test]
async fn stale_bindings_are_dropped_without_retries_or_releasing_live_workers() {
    let fake = Arc::new(Fake::new(&[]));
    let sessions = Arc::new(Sessions::default());
    *sessions.record.lock() = session();
    let service = NvimBindingService::new(
        sessions.clone(),
        fake.clone(),
        tokio::runtime::Handle::current(),
    );
    service.start();
    let mut params = json!({"sessionId":ID,"address":"  ","live":true});
    assert_eq!(
        service.bind(&params).await.unwrap_err().code,
        Some("INVALID_REQUEST")
    );
    params["address"] = "/tmp/fixture".into();
    service.bind(&params).await.unwrap();
    params["address"] = "/tmp/new".into();
    service.bind(&params).await.unwrap();
    service.settled().await;
    assert_eq!(service.binding(ID).unwrap()["address"], "/tmp/new");
    *sessions.record.lock() = Value::Null;
    service.settle(ID).await;
    assert!(service.binding(ID).is_none());
    fake.finish();
}

#[tokio::test]
async fn layout_refusals_do_not_resize_or_create_other_windows() {
    for dimensions in ["119\t40\t0", "202\t40\tZ", "202\t20\t0"] {
        let fake = Fake::new(&["hooks"]);
        {
            let mut steps = fake.steps.lock();
            steps.drain(0..6);
            steps[0]["stdout"] = dimensions.into();
        }
        let result = rebalance_nvim_window(&fake, "@8", "%1", &[ID.into()], None)
            .await
            .unwrap();
        assert!(result.is_none());
        assert_eq!(fake.calls.lock().len(), 2);
    }
}
#[tokio::test]
async fn cleanup_attempts_every_hook_and_window_option() {
    let fake = Fake::new(&["hooks"]);
    {
        let mut steps = fake.steps.lock();
        steps.drain(0..10);
        steps[1]["status"] = 1.into();
        steps[4]["status"] = 1.into();
    }
    let hooks = FleetNvimLayoutHooks {
        exec: &fake,
        node_path: "/test/node",
        cli_path: CLI,
        hook_path: None,
        fleet_pid: 42,
    };
    assert_eq!(
        hooks.remove(&check(true)).await.unwrap_err().message,
        "tmux failed to clean up nvim layout: pane-exited hook, Fleet process option"
    );
    fake.finish();
}
