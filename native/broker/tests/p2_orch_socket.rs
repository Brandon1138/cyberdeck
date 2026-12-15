//! Host only. In-process server with a short, isolated temp socket.
use cyberdeck_broker::{jsjson, lifecycle::run_broker, paths::AppPaths, store::OrchestratorStore};
use serde_json::{Value, json};
mod fixture {
    use super::{OrchestratorStore, jsjson};
    include!("oracles/p2-orch/fleet.rs");
}
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{Duration, timeout},
};

async fn frame(client: &mut BufReader<UnixStream>) -> Value {
    let mut reply = String::new();
    timeout(Duration::from_secs(10), client.read_line(&mut reply))
        .await
        .unwrap()
        .unwrap();
    jsjson::parse(&reply).unwrap()
}

async fn invalidation(client: &mut BufReader<UnixStream>) {
    assert_eq!(frame(client).await, json!({"type":"fleet-invalidated"}));
}

async fn request(client: &mut BufReader<UnixStream>, method: &str, params: Value) -> Value {
    let line = jsjson::stringify(&json!({"type":"request","id":1,"method":method,"params":params}))
        .unwrap();
    client
        .get_mut()
        .write_all(format!("{line}\n").as_bytes())
        .await
        .unwrap();
    let reply = frame(client).await;
    assert_eq!(reply["type"], "response", "{reply}");
    reply
}

async fn rpc(client: &mut BufReader<UnixStream>, method: &str, params: Value) -> Value {
    let frame = request(client, method, params).await;
    assert_eq!(frame["ok"], true, "{frame}");
    frame["result"].clone()
}

#[tokio::test]
async fn socket_orchestrator_writes_visible_to_other_clients() {
    let root = tempfile::Builder::new()
        .prefix("cd-orch-")
        .tempdir_in("/tmp")
        .unwrap();
    let state = root.path().join("state");
    let id = fixture::seed(&state);
    let actor = json!({"actorSessionId":id});
    let socket = root.path().join("test.sock");
    // Explicit temporary paths. Startup::recover installs for_state_mode(..., true).
    let run = tokio::spawn(run_broker(AppPaths {
        app_state_directory: state,
        broker_socket_path: socket.clone(),
    }));
    let mut operator = timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(stream) = UnixStream::connect(&socket).await {
                break BufReader::new(stream);
            }
            assert!(!run.is_finished(), "startup failed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut agent = BufReader::new(UnixStream::connect(&socket).await.unwrap());
    let describe = "agent.actor.describe";
    let ownership = "fleet.orchestratorOwnership";
    assert_eq!(
        rpc(&mut agent, ownership, json!({})).await[0]["sessionId"],
        id
    );
    let full = rpc(&mut agent, "fleet.snapshot", json!({})).await;
    assert_eq!(
        rpc(&mut agent, describe, actor.clone()).await["bound"],
        true
    );
    rpc(
        &mut operator,
        "orchestrator.peerCreate",
        json!({"cwd":"/","enabled":false}),
    )
    .await;
    rpc(
        &mut operator,
        "orchestrator.fableWorkers",
        json!({"cwd":"/","enabled":true}),
    )
    .await;
    let current = rpc(&mut agent, describe, actor.clone()).await;
    let caps = current["capabilities"].as_array().unwrap();
    assert!(caps.iter().any(|c| c == "worker.start.fable"));
    assert!(!caps.iter().any(|c| c == "orchestrator.create"));
    rpc(
        &mut operator,
        "orchestrator.cavemanWorkers",
        json!({"enabled":true}),
    )
    .await;
    assert_eq!(
        rpc(&mut agent, "orchestrator.cavemanWorkers", json!({})).await["enabled"],
        true
    );
    rpc(&mut agent, "fleet.subscribe", json!({})).await;
    rpc(
        &mut agent,
        "local.worker.v1.subscribe",
        json!({"schemaVersion":1}),
    )
    .await;
    assert_eq!(
        rpc(&mut operator, "orchestrator.reset", json!({"cwd":"/"})).await["reset"],
        true
    );
    invalidation(&mut agent).await;
    assert_eq!(rpc(&mut agent, describe, actor).await["bound"], false);
    assert_eq!(rpc(&mut agent, ownership, json!({})).await, json!([]));
    let delta = rpc(
        &mut agent,
        "fleet.snapshot",
        json!({"version":full["version"]}),
    )
    .await;
    fixture::check_delta(&full, &delta, &id);

    assert_eq!(
        rpc(&mut operator, "orchestrator.reset", json!({"cwd":"/"})).await["reset"],
        false
    );
    invalidation(&mut agent).await;
    rpc(&mut operator, "orchestrator.peerCreate", json!({"cwd":"/"})).await;
    invalidation(&mut agent).await;
    let denied = rpc(
        &mut operator,
        "agent.orchestrator.create",
        json!({"actorSessionId":id,"cwd":"/","provider":"claude","model":"opus","reason":"test"}),
    )
    .await;
    assert_eq!(denied["outcome"], "DENIED");
    invalidation(&mut agent).await;
    // The subscribed caller's own response must also precede its push.
    rpc(&mut agent, "orchestrator.peerCreate", json!({"cwd":"/"})).await;
    invalidation(&mut agent).await;

    let err = request(&mut operator, "orchestrator.reset", json!({})).await;
    assert_eq!(err["error"]["code"], "INVALID_REQUEST");
    rpc(
        &mut operator,
        "orchestrator.fableWorkers",
        json!({"cwd":"/"}),
    )
    .await;
    rpc(&mut operator, "orchestrator.cavemanWorkers", json!({})).await;
    let mut line = String::new();
    assert!(
        timeout(Duration::from_millis(300), agent.read_line(&mut line))
            .await
            .is_err(),
        "{line}"
    );
    rpc(&mut operator, "broker.shutdown", json!({})).await;
    run.await.unwrap().unwrap();
}
