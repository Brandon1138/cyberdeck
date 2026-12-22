use super::*;
use crate::{
    methods::notify,
    store::{self, notifications::Stamps},
};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

const NOW: &str = "2026-12-15T00:00:00.123Z";
fn sources() -> Sources {
    let next = AtomicUsize::new(100);
    Sources::new(
        || NOW.into(),
        move || {
            format!(
                "10000000-0000-4000-8000-{:012}",
                next.fetch_add(1, Ordering::Relaxed)
            )
        },
    )
}
pub(crate) fn seed(root: &Path, fixture: &str) -> Value {
    let fixture = jsjson::parse(&fixture.replace("$STATE", root.to_str().unwrap())).unwrap();
    for row in fixture["before"].as_array().unwrap() {
        let path = root.join(row["path"].as_str().unwrap());
        if let Some(body) = row["body"].as_str() {
            fs::write(&path, body).unwrap()
        } else {
            fs::create_dir(&path).unwrap()
        }
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(row["mode"].as_u64().unwrap() as u32),
        )
        .unwrap();
    }
    fixture
}
fn tree(root: &Path, dir: &Path, out: &mut Vec<Value>) {
    for item in fs::read_dir(dir).unwrap() {
        let path = item.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".lock.sqlite")
        {
            continue;
        }
        let meta = fs::symlink_metadata(&path).unwrap();
        let mut row = json!({"path":path.strip_prefix(root).unwrap(),"mode":meta.permissions().mode()&0o7777});
        if meta.is_dir() {
            tree(root, &path, out)
        } else {
            assert!(meta.is_file());
            row["body"] = fs::read_to_string(path).unwrap().into();
        }
        out.push(row);
    }
}
pub(crate) fn check_tree(root: &Path, fixture: &Value) {
    let mut actual = vec![];
    tree(root, root, &mut actual);
    actual.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let expected = fixture["after"].as_array().unwrap();
    assert_eq!(
        actual.len(),
        expected.len(),
        "{:?}",
        actual.iter().map(|r| &r["path"]).collect::<Vec<_>>()
    );
    for (a, e) in actual.iter().zip(expected) {
        assert_eq!(a["path"], e["path"]);
        assert_eq!(a["mode"], e["mode"], "mode for {}", e["path"]);
        assert_eq!(a["body"], e["body"], "contents for {}", e["path"]);
    }
}
pub(crate) fn check(call: &Value, outcome: MethodResult) {
    let v = match outcome {
        Ok(v) => json!({"result":v}),
        Err(e) => json!({"error":{"code":e.code,"message":e.message}}),
    };
    let expected = if let Some(r) = call.get("result") {
        json!({"result":r})
    } else {
        json!({"error":call["error"]})
    };
    assert_eq!(
        jsjson::stringify(&v).unwrap(),
        jsjson::stringify(&expected).unwrap(),
        "{} {}",
        call["method"],
        call["params"]
    );
}
struct Accept;
impl store::jobs::Adapter for Accept {
    fn dispatch(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn cancel(&self, p: &Value) -> store::Result<Value> {
        Ok(json!({"accepted":true,"jobId":p["jobId"]}))
    }
}
#[test]
fn jobs_wire_and_durable_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let f = seed(
        tmp.path(),
        include_str!("../../tests/oracles/rt-jobs/jobs.json"),
    );
    let service = ControlMethods::for_state(
        Arc::new(ReadContext {
            state_dir: tmp.path().into(),
        }),
        sources(),
    );
    service.start().unwrap();
    service
        .jobs
        .lock()
        .as_mut()
        .unwrap()
        .0
        .register_adapter("codex", Box::new(Accept));
    for c in f["calls"].as_array().unwrap() {
        check(c, service.call(c["method"].as_str().unwrap(), &c["params"]));
    }
    check_tree(tmp.path(), &f);
}
pub(crate) struct Fixed(pub u32);
impl Stamps for Fixed {
    fn now(&self) -> String {
        NOW.into()
    }
    fn id(&self) -> String {
        format!("10000000-0000-4000-8000-{:012}", self.0)
    }
}
impl store::strigoi::Environment for Fixed {
    fn now(&self) -> String {
        NOW.into()
    }
    fn uuid(&self) -> String {
        self.id()
    }
}
impl notify::Runtime for Fixed {}
impl crate::methods::strigoi::Runtime for Fixed {
    fn legacy_probe(&self, _: &Value, _: &Value) -> MethodResult {
        Ok(
            json!({"observedAt":NOW,"homeDirectory":"/managed","socketPath":"/fake","daemonIdentitySha256":"f".repeat(64),"daemonPid":20,"kind":"host-group-absent-and-managed-daemon-empty"}),
        )
    }
}
#[test]
fn workflow_wire_and_durable_append() {
    let tmp = tempfile::tempdir().unwrap();
    let f = seed(
        tmp.path(),
        include_str!("../../tests/oracles/rt-jobs/workflow.json"),
    );
    let service = ControlMethods::for_state(
        Arc::new(ReadContext {
            state_dir: tmp.path().into(),
        }),
        sources(),
    );
    let feed = Arc::new(notify::Feed::open(tmp.path()));
    assert!(
        service
            .shared
            .coordination
            .feed
            .set(Arc::downgrade(&feed))
            .is_ok()
    );
    for c in f["calls"].as_array().unwrap() {
        check(c, service.call(c["method"].as_str().unwrap(), &c["params"]));
    }
    check_tree(tmp.path(), &f);
}

async fn rpc_call(registry: &MethodRegistry, name: &str, params: Value) -> MethodResult {
    use crate::{
        protocol::{ClientFrame, RequestFrame, ServerFrame},
        server::Connection,
    };
    let (conn, _events) = Connection::new();
    let request = ClientFrame::Request(RequestFrame {
        id: 1,
        method: name.into(),
        params: RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
    });
    match registry.dispatch(&conn, request).await {
        ServerFrame::Response { outcome, .. } => outcome,
        _ => panic!(),
    }
}

#[tokio::test]
async fn writable_registry_routes_and_refreshes_the_hot_projection() {
    let tmp = tempfile::tempdir().unwrap();
    let f = seed(
        tmp.path(),
        include_str!("../../tests/oracles/rt-jobs/workflow.json"),
    );
    let paths = crate::paths::AppPaths {
        app_state_directory: tmp.path().into(),
        broker_socket_path: tmp.path().join("unused"),
    };
    let shadow = MethodRegistry::for_state_mode(&paths, None, false).unwrap();
    let registry = MethodRegistry::for_state_mode(&paths, None, true).unwrap();
    for method in [
        "job.submit",
        "job.delegate",
        "job.cancel",
        "agent.workflow.send",
        "agent.instruction.flush",
        "fleet.project.add",
        "fleet.project.remove",
        "strigoi.submit",
        "strigoi.configure",
        "strigoi.legacyRetirementConfirm",
        "strigoi.legacyRetirementInspect",
        "nvim.bind",
    ] {
        assert_eq!(
            rpc_call(&shadow, method, json!({})).await.unwrap_err().code,
            "METHOD_NOT_FOUND",
            "{method}"
        );
        let e = rpc_call(&registry, method, json!({})).await.unwrap_err();
        match method {
            "strigoi.legacyRetirementInspect" => {
                assert_eq!(e.code, "STRIGOI_LEGACY_TARGET_REQUIRED")
            }
            _ => assert_eq!(e.code, "INVALID_REQUEST", "{method}"),
        }
    }
    let count = || async {
        rpc_call(&registry, "workflow.list", json!({}))
            .await
            .unwrap()[0]["messageCount"]
            .clone()
    };
    assert_eq!(count().await, 0);
    let params = f["calls"][0]["params"].clone();
    rpc_call(&registry, "agent.workflow.send", params.clone())
        .await
        .unwrap();
    assert_eq!(count().await, 1);
    rpc_call(&registry, "agent.workflow.send", params)
        .await
        .unwrap();
    assert_eq!(count().await, 1);
}

struct FakeSessions;
impl crate::nvim::SessionLookupPort for FakeSessions {
    fn get(&self, id: &str) -> crate::tmux::Result<Value> {
        Ok(json!({"id":id,"cwd":"/work","executionState":"active"}))
    }
    fn on_session_update(&self, _: crate::nvim::Listener) -> crate::nvim::Unsubscribe {
        Box::new(|| {})
    }
}
impl crate::tmux::Executor for FakeSessions {
    fn run<'a>(
        &'a self,
        _: &'a str,
        _: &'a [&'a str],
        _: crate::tmux::Mode,
    ) -> futures::future::BoxFuture<'a, crate::tmux::Output> {
        panic!("no command should be run")
    }
}
#[tokio::test]
async fn binding_uses_the_started_shared_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let mut registry = MethodRegistry::broker(None, || 0);
    let bindings = Arc::new(crate::nvim::NvimBindingService::new(
        Arc::new(FakeSessions),
        Arc::new(FakeSessions),
        tokio::runtime::Handle::current(),
    ));
    bindings.start();
    register_runtime(
        &mut registry,
        Arc::new(ReadContext {
            state_dir: tmp.path().into(),
        }),
        Some(bindings.clone()),
    );
    let id = Fixed(1).id();
    let p = json!({"sessionId":id,"address":"  /fake  ","live":true});
    let binding = rpc_call(&registry, "nvim.bind", p).await.unwrap();
    assert_eq!(
        binding,
        json!({"sessionId":id,"address":"/fake","worktree":"/work"})
    );
    assert_eq!(bindings.binding(&id), Some(binding));
    assert_eq!(
        rpc_call(
            &registry,
            "nvim.bind",
            json!({"sessionId":id,"address":" ","live":true})
        )
        .await
        .unwrap_err()
        .code,
        "INVALID_REQUEST"
    );
    bindings.stop();
}

#[derive(Default)]
struct Composer(AtomicUsize);
impl notify::Runtime for Composer {
    fn submit(&self, _: &Value, source: &str) -> Option<MethodResult> {
        assert_eq!(source, "orchestrator");
        Some(Ok(match self.0.fetch_add(1, Ordering::Relaxed) {
            0 => json!({"state":"queued","hold":"observation-changed","at":NOW}),
            1 => json!({"state":"rendered","at":NOW,"expectedTurn":1}),
            _ => panic!("rendered input must not be retyped"),
        }))
    }
}
#[test]
fn wake_wire_and_durable_retry_only_before_render() {
    let tmp = tempfile::tempdir().unwrap();
    let f = seed(
        tmp.path(),
        include_str!("../../tests/oracles/rt-jobs/wake.json"),
    );
    // Both sides must evaluate session retention at the oracle clock. Using
    // wall time makes this fixture lose its target after the retention window.
    let shared = Shared::at(
        Arc::new(ReadContext {
            state_dir: tmp.path().into(),
        }),
        jsjson::date_parse_ms(NOW).unwrap(),
    );
    let service = ControlMethods::new(shared.clone(), sources());
    let composer = Arc::new(Composer::default());
    let feed = Arc::new(notify::Feed::new(
        shared.clone(),
        Arc::new(crate::projection::agents::AgentsView::new(shared)),
        Arc::new(Fixed(101)),
        composer.clone(),
    ));
    assert!(
        service
            .shared
            .coordination
            .feed
            .set(Arc::downgrade(&feed))
            .is_ok()
    );
    for c in f["calls"].as_array().unwrap() {
        check(c, service.call(c["method"].as_str().unwrap(), &c["params"]));
    }
    assert_eq!(composer.0.load(Ordering::Relaxed), 2);
    check_tree(tmp.path(), &f);
}
