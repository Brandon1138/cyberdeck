use super::*;
use crate::{runtime::process::resident, store::files};
use uuid::Uuid;

async fn rpc(reg: &MethodRegistry, conn: &Connection, method: &str, params: Value) -> MethodResult {
    let frame = ClientFrame::Request(RequestFrame {
        id: 1,
        method: method.into(),
        params: RawValue::from_string(params.to_string()).unwrap(),
    });
    let ServerFrame::Response { outcome, .. } = reg.dispatch(conn, frame).await else {
        panic!("missing response")
    };
    outcome
}
fn permit(root: &Path, id: Uuid) {
    files::write_atomic_private_file(
        &root.join(format!("maintenance-{id}.operator")),
        std::process::id().to_string(),
    )
    .unwrap();
}
async fn maintenance(reg: &MethodRegistry, conn: &Connection, id: Uuid, action: &str) -> Value {
    rpc(
        reg,
        conn,
        "strigoi.maintenance",
        json!({"action":action,"requestId":id}),
    )
    .await
    .unwrap()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paired_broker_maintenance_restarts_without_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    files::ensure_private_directory(root).unwrap();
    let _fixture = resident::paired::enable(root);
    let reg = open(root).await;
    start(&reg).await;
    call(
        &reg,
        "strigoi.configure",
        json!({"provider":"codex","cwd":root,"model":"gpt-5.6-sol"}),
    )
    .await
    .unwrap();
    eventually("resident launch", async || {
        call(&reg, "strigoi.inspect", json!({})).await.unwrap()["readiness"] == "passive"
    })
    .await;
    let before = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
    let id = before["runtime"]["id"].as_str().unwrap();
    let req = Uuid::new_v4();
    let (mut conn, _rx) = Connection::new();
    let (peer, _other) = std::os::unix::net::UnixStream::pair().unwrap();
    conn.operator_peer = resident::peer(&peer);
    let params = json!({"action":"prepare","requestId":req,"approval":{"kind":"operator-request","quote":"test"}});
    assert_eq!(
        rpc(&reg, &conn, "strigoi.maintenance", params.clone())
            .await
            .unwrap_err()
            .code,
        "STRIGOI_OPERATOR_REQUIRED"
    );
    permit(root, req);
    assert_eq!(
        call(&reg, "strigoi.maintenance", params.clone())
            .await
            .unwrap_err()
            .code,
        "STRIGOI_OPERATOR_REQUIRED"
    );
    let path = resident::Manifest::path(root);
    let saved = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    let held = maintenance(&reg, &conn, req, "prepare").await;
    assert_eq!(held["reason"], "unsupported-broker-local-resident");
    assert_eq!(held["ready"], false);
    assert_eq!(
        call(&reg, "strigoi.inspect", json!({})).await.unwrap()["ownership"],
        "owned"
    );
    files::write_atomic_private_file(&path, &saved).unwrap();
    let live = reg.runtime().unwrap();
    let other = Uuid::new_v4().to_string();
    live.insert(
        json!({"id":other,"executionState":"active","exitCode":null}),
        false,
    )
    .unwrap();
    assert_eq!(
        maintenance(&reg, &conn, req, "prepare").await["reason"],
        "other-live-sessions"
    );
    // The operator can accept losing the others. Aborting must then hand the
    // resident back even though those sessions are still running.
    let accepted = Uuid::new_v4();
    permit(root, accepted);
    let scoped = json!({"action":"prepare","requestId":accepted,"stopOtherSessions":true,
        "approval":{"kind":"operator-request","quote":"test"}});
    let mut late = scoped.clone();
    late["action"] = "status".into();
    late.as_object_mut().unwrap().remove("approval");
    assert_eq!(
        rpc(&reg, &conn, "strigoi.maintenance", late)
            .await
            .unwrap_err()
            .code,
        "INVALID_REQUEST"
    );
    let detached = rpc(&reg, &conn, "strigoi.maintenance", scoped.clone())
        .await
        .unwrap();
    assert_eq!(detached["phase"], "detached", "{detached}");
    assert_eq!(
        rpc(&reg, &conn, "strigoi.maintenance", scoped)
            .await
            .unwrap(),
        detached
    );
    // A replay without the choice cannot narrow what was already recorded.
    assert_eq!(
        maintenance(&reg, &conn, accepted, "prepare").await["reason"],
        "identity-mismatch"
    );
    assert_eq!(maintenance(&reg, &conn, accepted, "status").await, detached);
    let returned = maintenance(&reg, &conn, accepted, "abort").await;
    assert_eq!(returned["phase"], "aborted", "{returned}");
    assert_eq!(
        maintenance(&reg, &conn, accepted, "status").await["phase"],
        "aborted"
    );
    live.remove(&other);
    let target = json!({"sessionId":id});
    rpc(&reg, &conn, "session.attach", target.clone())
        .await
        .unwrap();
    assert_eq!(
        maintenance(&reg, &conn, req, "prepare").await["phase"],
        "held"
    );
    rpc(&reg, &conn, "session.detach", target.clone())
        .await
        .unwrap();
    let proof = rpc(&reg, &conn, "strigoi.maintenance", params)
        .await
        .unwrap();
    assert_eq!(proof["phase"], "detached", "{proof}");
    assert_eq!(proof["ready"], true);
    assert_eq!(proof["sessionId"], id);
    assert_eq!(proof["incarnation"], before["state"]["incarnation"]);
    assert_eq!(proof["generation"], before["runtime"]["generation"]);
    assert_eq!(maintenance(&reg, &conn, req, "prepare").await, proof);
    assert!(
        call(&reg, "strigoi.submit", json!({"message":"blocked"}))
            .await
            .is_err()
    );
    assert!(
        rpc(&reg, &conn, "session.attach", target.clone())
            .await
            .is_err()
    );
    assert!(live.session(id).unwrap().lock().handle.is_none());
    drop(live);
    assert!(call(&reg, "broker.shutdown", json!({})).await.is_err());
    fs::remove_file(&path).unwrap();
    assert!(
        rpc(&reg, &conn, "broker.shutdown", json!({}))
            .await
            .is_err()
    );
    files::write_atomic_private_file(&path, &saved).unwrap();
    assert_eq!(
        rpc(&reg, &conn, "broker.shutdown", json!({}))
            .await
            .unwrap()["shuttingDown"],
        true
    );
    close(reg).await;
    let reg = open(root).await;
    start(&reg).await;
    let pending = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
    assert_eq!(pending["ownership"], "unknown");
    assert_eq!(
        pending["state"]["incarnation"],
        before["state"]["incarnation"]
    );
    assert_eq!(maintenance(&reg, &conn, req, "status").await, proof);
    let next = Uuid::new_v4();
    permit(root, next);
    assert_eq!(
        maintenance(&reg, &conn, next, "adopt").await["phase"],
        "held"
    );
    let adopted = maintenance(&reg, &conn, req, "adopt").await;
    assert_eq!(adopted["phase"], "attached", "{adopted}");
    assert_eq!(adopted["supervisorPid"], proof["supervisorPid"]);
    assert_eq!(maintenance(&reg, &conn, req, "adopt").await, adopted);
    assert_eq!(maintenance(&reg, &conn, req, "prepare").await, adopted);
    let after = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
    assert_eq!(after["ownership"], "owned");
    assert_eq!(after["runtime"]["pid"], before["runtime"]["pid"]);
    assert_eq!(after["runtime"]["id"], id);
    assert_eq!(
        after["state"]["activeBinding"],
        before["state"]["activeBinding"]
    );
    assert_eq!(reg.runtime().unwrap().list().len(), 1);
    assert_eq!(
        maintenance(&reg, &conn, next, "prepare").await["phase"],
        "detached"
    );
    assert_eq!(
        maintenance(&reg, &conn, next, "abort").await["phase"],
        "aborted"
    );
    assert_eq!(
        maintenance(&reg, &conn, req, "prepare").await["phase"],
        "held"
    );
    let stop = Uuid::new_v4();
    permit(root, stop);
    assert_eq!(
        maintenance(&reg, &conn, stop, "prepare").await["phase"],
        "detached"
    );
    call(&reg, "strigoi.suspend", json!({})).await.unwrap();
    assert_eq!(
        maintenance(&reg, &conn, stop, "adopt").await["phase"],
        "held"
    );
    assert!(!path.exists());
    assert_eq!(
        call(&reg, "strigoi.inspect", json!({})).await.unwrap()["state"]["desired"],
        "suspended"
    );
    close(reg).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn accepted_maintenance_shuts_down_past_other_sessions_and_keeps_the_resident() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    files::ensure_private_directory(root).unwrap();
    let _fixture = resident::paired::enable(root);
    let reg = open(root).await;
    start(&reg).await;
    call(
        &reg,
        "strigoi.configure",
        json!({"provider":"codex","cwd":root,"model":"gpt-5.6-sol"}),
    )
    .await
    .unwrap();
    eventually("resident launch", async || {
        call(&reg, "strigoi.inspect", json!({})).await.unwrap()["readiness"] == "passive"
    })
    .await;
    let before = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
    let (mut conn, _rx) = Connection::new();
    let (peer, _other) = std::os::unix::net::UnixStream::pair().unwrap();
    conn.operator_peer = resident::peer(&peer);
    let live = reg.runtime().unwrap();
    let other = Uuid::new_v4().to_string();
    live.insert(
        json!({"id":other,"executionState":"active","exitCode":null}),
        false,
    )
    .unwrap();
    let req = Uuid::new_v4();
    permit(root, req);
    // A resident still settling after launch refuses without reserving anything,
    // so the same request can simply be repeated.
    let mut proof = json!(null);
    for _ in 0..200 {
        proof = rpc(
            &reg,
            &conn,
            "strigoi.maintenance",
            json!({"action":"prepare","requestId":req,"stopOtherSessions":true,
                "approval":{"kind":"operator-request","quote":"test"}}),
        )
        .await
        .unwrap();
        if proof["reason"] != "resident-busy" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(proof["phase"], "detached", "{proof}");
    // Shutdown rereads the recorded choice while the other session still runs.
    assert_eq!(
        rpc(&reg, &conn, "broker.shutdown", json!({}))
            .await
            .unwrap()["shuttingDown"],
        true
    );
    live.remove(&other);
    drop(live);
    close(reg).await;
    let reg = open(root).await;
    start(&reg).await;
    let adopted = maintenance(&reg, &conn, req, "adopt").await;
    assert_eq!(adopted["phase"], "attached", "{adopted}");
    let after = call(&reg, "strigoi.inspect", json!({})).await.unwrap();
    assert_eq!(after["ownership"], "owned");
    assert_eq!(after["runtime"]["pid"], before["runtime"]["pid"]);
    assert_eq!(after["runtime"]["id"], before["runtime"]["id"]);
    close(reg).await;
}
