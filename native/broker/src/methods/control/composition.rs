use super::*;
use crate::{
    paths::AppPaths,
    protocol::{ClientFrame, RequestFrame, ServerFrame},
    runtime::contract::{
        LaunchPlan, ProviderLaunchSpec, ProviderSessionAdapter, SessionLookupPort,
    },
    server::{Connection, writers},
    store::transcript_lines::claude_project_slug,
};
use serde_json::json;
use std::{fs, path::Path, process::Stdio, time::Duration};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/rt-wire.sh");

struct Shell(&'static str, &'static str);
impl ProviderSessionAdapter for Shell {
    fn id(&self) -> &str {
        self.0
    }
    fn build_launch_spec(
        &self,
        row: &Value,
        _: Option<&str>,
    ) -> crate::runtime::Result<LaunchPlan> {
        let cwd = row["cwd"].as_str().unwrap();
        let mut launch = ProviderLaunchSpec {
            executable: "/bin/sh".into(),
            cwd: cwd.into(),
            ..Default::default()
        };
        if self.0 == "claude" {
            let dir = Path::new(cwd)
                .join("projects")
                .join(claude_project_slug(cwd));
            fs::create_dir_all(&dir)?;
            let path = dir.join(format!("{}.jsonl", row["id"].as_str().unwrap()));
            launch.args = vec![
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/rt-session-core.sh"
                )
                .into(),
            ];
            launch
                .env
                .insert("TRANSCRIPT".into(), path.to_string_lossy().into());
        } else {
            assert_eq!(row["kind"], "orchestrator");
            assert!(
                row["providerInstructions"]
                    .as_str()
                    .unwrap()
                    .contains("Strigoi")
            );
            launch.args = vec![FIXTURE.into(), self.1.into()];
        }
        Ok(LaunchPlan {
            launch,
            files: vec![],
        })
    }
    fn build_resume_spec(&self, r: &Value) -> crate::runtime::Result<LaunchPlan> {
        self.build_launch_spec(r, None)
    }
}

async fn call(reg: &MethodRegistry, name: &str, params: Value) -> MethodResult {
    let (conn, _rx) = Connection::new();
    let frame = ClientFrame::Request(RequestFrame {
        id: 1,
        method: name.into(),
        params: RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
    });
    let ServerFrame::Response { outcome, .. } = reg.dispatch(&conn, frame).await else {
        panic!("missing {name} response")
    };
    outcome
}
async fn eventually(stage: &str, mut condition: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect(stage);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn writable_registry_routes_worker_job_resident_editor_and_drains() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let paths = AppPaths {
        app_state_directory: root.into(),
        broker_socket_path: root.join("unused"),
    };
    let reg = writers::spawn(move || MethodRegistry::for_state_mode(&paths, Some(3), true))
        .await
        .unwrap()
        .unwrap();
    let live = reg.runtime().unwrap();
    let core = reg.sessions().unwrap();
    assert!(Arc::ptr_eq(core.registry(), &live));
    for provider in ["claude", "codex"] {
        live.register_adapter(Arc::new(Shell(provider, "resident")));
    }
    let feed = reg.feed.clone().unwrap();
    let control = feed.control.get().unwrap().upgrade().unwrap();
    assert!(
        control
            .job_spawn
            .set(Arc::new(|command| {
                assert_eq!(command.executable, "claude");
                tokio::process::Command::new("/bin/sh")
                    .args([FIXTURE, "dispatch"])
                    .env_clear()
                    .current_dir(&command.cwd)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
            }))
            .is_ok()
    );
    writers::spawn({
        let feed = feed.clone();
        move || {
            feed.start(tokio::runtime::Handle::current()).unwrap();
            feed.start_control().unwrap();
            feed.start_resident();
        }
    })
    .await
    .unwrap();

    let mut request = json!({"provider":"claude","cwd":root,"sandbox":"read-only","detached":true});
    let worker = call(&reg, "session.start", request.clone()).await.unwrap();
    let id = worker["id"].as_str().unwrap();
    eventually("worker settlement", async || {
        live.ready_for_instruction(id).await.unwrap();
        core.worker_truth(id).unwrap()["canonicalTurns"] == 1
    })
    .await;
    let health = call(&reg, "execution.health", json!({})).await.unwrap();
    assert_eq!(health["configured"], false);
    assert_eq!(health["records"][0]["ref"]["sessionId"], id);
    assert_eq!(health["records"][0]["phase"], "running");
    assert_eq!(health["records"][0]["ref"], worker["execution"]);
    request["executor"] = "orbstack-container".into();
    let err = call(&reg, "session.start", request).await.unwrap_err();
    assert_eq!(err.code, "EXECUTOR_UNAVAILABLE", "{err:?}");
    assert_eq!(err.message, "EXECUTOR_UNAVAILABLE");

    let job = call(
        &reg,
        "job.submit",
        json!({"request":{"provider":"claude","model":"sonnet","cwd":root,
        "sandbox":"workspace-write","instruction":"local wire job"},"idempotencyKey":"wire"}),
    )
    .await
    .unwrap();
    assert_eq!(job["job"]["lifecycle"]["status"], "dispatched", "{job}");
    eventually("job settlement", async || {
        let jobs = call(&reg, "job.list", json!({})).await.unwrap();
        jobs[0]["record"]["lifecycle"]["status"] == "settled"
    })
    .await;
    let jobs = call(&reg, "job.list", json!({})).await.unwrap();
    assert_eq!(jobs[0]["record"]["id"], job["job"]["id"]);
    // The TS adapter deliberately refuses to infer success from a JSON frame.
    assert_eq!(
        jobs[0]["record"]["lifecycle"]["result"]["error"]["code"],
        "DISPATCH_REJECTED"
    );
    assert!(
        fs::read_to_string(root.join("job-input"))
            .unwrap()
            .contains("local wire job")
    );

    call(
        &reg,
        "strigoi.configure",
        json!({"provider":"codex","cwd":root,"model":"gpt-5.6-sol"}),
    )
    .await
    .unwrap();
    let mut status = Value::Null;
    let ready = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            status = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
            if status["readiness"] == "passive" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(ready.is_ok(), "{status}");
    let resident = status["state"]["activeBinding"]["sessionId"]
        .as_str()
        .unwrap();
    assert_eq!(status["ownership"], "owned");
    assert_eq!(
        status["state"]["activeGeneration"],
        core.get(resident).unwrap()["generation"]
    );
    eventually("resident readiness", async || {
        live.ready_for_instruction(resident).await.unwrap()
    })
    .await;
    let accepted = call(
        &reg,
        "strigoi.submit",
        json!({"message":"wire resident","messageId":"10000000-0000-4000-8000-000000000003"}),
    )
    .await
    .unwrap();
    assert_eq!(accepted["targetSessionId"], resident, "{accepted}");
    eventually("resident input", async || {
        tokio::fs::read(root.join("resident-input"))
            .await
            .is_ok_and(|s| s == b"\x1b[200~wire resident\x1b[201~\x1b[13u")
    })
    .await;

    let service = reg.nvim().unwrap();
    assert!(Arc::ptr_eq(&service, &core.nvim().unwrap()));
    let bound = call(
        &reg,
        "nvim.bind",
        json!({"sessionId":id,"address":root.join("unused-editor"),"live":false}),
    )
    .await
    .unwrap();
    assert_eq!(service.binding(id), Some(bound));
    let target = json!({"sessionId":resident});
    call(&reg, "session.stopOne", target.clone()).await.unwrap();
    assert_eq!(
        call(&reg, "strigoi.inspect", json!({})).await.unwrap()["state"]["desired"],
        "suspended"
    );
    assert_eq!(
        call(&reg, "session.resume", target).await.unwrap_err().code,
        "STRIGOI_RESUME_REQUIRES_LIFECYCLE"
    );

    writers::spawn(move || feed.shutdown("shutdown"))
        .await
        .unwrap()
        .unwrap();
    let execution = reg.execution().unwrap();
    execution.executions.close_admission().await;
    core.shutdown().await.unwrap();
    execution.close().await;
    assert!(service.binding(id).is_none());
    for id in [id, resident] {
        assert!(!core.get(id).unwrap()["exitCode"].is_null());
        // Retained handles remain owned for terminal replay after exit.
        assert!(!live.session(id).unwrap().lock().active());
        assert_eq!(core.worker_truth(id).unwrap()["terminal"], true);
    }
    assert_eq!(execution.health()["records"][0]["phase"], "stopped");
}

#[path = "writable.rs"]
mod writable;
