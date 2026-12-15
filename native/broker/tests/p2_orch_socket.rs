//! Host only. In-process server with a short, isolated temp socket.
use cyberdeck_broker::{
    jsjson,
    methods::{agents, orchestrators},
    projection::{context::ReadContext, sessions::Sessions},
    server::{BrokerServer, MethodRegistry},
    store::OrchestratorStore,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{Duration, timeout},
};

async fn rpc(client: &mut BufReader<UnixStream>, method: &str, params: Value) -> Value {
    let line = jsjson::stringify(&json!({"type":"request","id":1,"method":method,"params":params}))
        .unwrap();
    client
        .get_mut()
        .write_all(format!("{line}\n").as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    timeout(Duration::from_secs(10), client.read_line(&mut reply))
        .await
        .unwrap()
        .unwrap();
    let frame = jsjson::parse(&reply).unwrap();
    assert_eq!(frame["ok"], true, "{reply}");
    frame["result"].clone()
}

#[tokio::test]
async fn socket_orchestrator_writes_visible_to_other_clients() {
    let root = tempfile::Builder::new()
        .prefix("cd-orch-")
        .tempdir_in("/tmp")
        .unwrap();
    let ctx = Arc::new(ReadContext {
        state_dir: root.path().into(),
    });
    let binding = jsjson::parse(
        include_str!("oracles/p2-orch/controllers.jsonl")
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    OrchestratorStore::new(root.path())
        .put(&binding["binding"])
        .unwrap();
    let actor = json!({"actorSessionId":binding["binding"]["sessionId"]});
    let mut registry = MethodRegistry::broker(None, || 0);
    let sessions = Arc::new(Sessions::open(ctx.clone()).unwrap());
    orchestrators::register(&mut registry, ctx.clone(), sessions);
    agents::register(&mut registry, ctx);
    let socket = root.path().join("test.sock");
    let mut server = BrokerServer::bind(&socket, registry).await.unwrap();
    let run = tokio::spawn(async move {
        server.serve_until(std::future::pending()).await.unwrap();
        server.close().await.unwrap();
    });
    let mut operator = BufReader::new(UnixStream::connect(&socket).await.unwrap());
    let mut agent = BufReader::new(UnixStream::connect(&socket).await.unwrap());
    let describe = "agent.actor.describe";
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
    rpc(&mut operator, "orchestrator.reset", json!({"cwd":"/"})).await;
    assert_eq!(rpc(&mut agent, describe, actor).await["bound"], false);
    rpc(&mut operator, "broker.shutdown", json!({})).await;
    run.await.unwrap();
}
