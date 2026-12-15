//! Host only: explicitly isolated registry, state tree and Unix socket.
use cyberdeck_broker::{
    jsjson,
    methods::{agents, strigoi},
    projection::context::ReadContext,
    server::{BrokerServer, MethodRegistry, ShutdownReason},
};
use serde_json::{Value, json};
use std::{fs, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

async fn request(
    client: &mut BufReader<UnixStream>,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let request = json!({"type":"request","id":id,"method":method,"params":params});
    let body = format!("{}\n", jsjson::stringify(&request).unwrap());
    client.get_mut().write_all(body.as_bytes()).await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), client.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let reply = jsjson::parse(&line).unwrap();
    assert_eq!(reply["id"], id);
    assert_eq!(reply["ok"], true, "{line}");
    reply["result"].clone()
}

#[tokio::test]
async fn socket_strigoi_write_then_cached_agent_reads() {
    let tmp = tempfile::Builder::new()
        .prefix("cd-sp2-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = tmp.path().join("state");
    let fixture = jsjson::parse(include_str!("oracles/p2-strigoi/agent.json")).unwrap();
    for (name, row) in fixture["before"].as_object().unwrap() {
        if let Some(body) = row["body"].as_str() {
            fs::write(root.join(name), body).unwrap();
        } else {
            fs::create_dir_all(root.join(name)).unwrap();
        }
    }
    let socket = tmp.path().join("test.sock");
    let ctx = Arc::new(ReadContext { state_dir: root });
    let mut registry = MethodRegistry::broker(None, || 0);
    agents::register(&mut registry, ctx.clone());
    strigoi::register(&mut registry, ctx);
    let mut server = BrokerServer::bind(&socket, registry).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let serving = tokio::spawn(async move {
        server
            .serve_until(async {
                let _ = rx.await;
                ShutdownReason::Request
            })
            .await
            .unwrap();
        server.close().await.unwrap();
    });
    let mut client = BufReader::new(UnixStream::connect(&socket).await.unwrap());
    let before = request(&mut client, 1, "strigoi.inspect", json!({})).await;
    assert_eq!(before["state"]["revision"], 1);
    let actor = &before["state"]["activeBinding"]["sessionId"];
    let packet = request(
        &mut client,
        2,
        "agent.strigoi.checkpoint",
        json!({"actorSessionId":actor,"prose":"new","mutationId":"checkpoint"}),
    )
    .await;
    let page = request(
        &mut client,
        3,
        "agent.strigoi.read",
        json!({"actorSessionId":actor,"packet":packet}),
    )
    .await;
    assert_eq!(page["packet"]["prose"], "new");
    assert_eq!(page["sources"][0]["kind"], "artifact");
    let ack = request(
        &mut client,
        4,
        "agent.strigoi.acknowledge",
        json!({
            "actorSessionId": actor,
            "mutationId": "ack",
            "packetHash": packet["sha256"],
            "coverageId": packet["coverageId"],
            "handledSourceIds": [page["sources"][0]["coverageSourceId"]],
            "account": "reviewed"
        }),
    )
    .await;
    assert_eq!(ack, json!({"acknowledged":true}));
    let after = request(&mut client, 5, "strigoi.inspect", json!({})).await;
    assert_eq!(after["state"]["revision"], 3);
    assert_eq!(after["state"]["latestPacket"], packet);
    assert_eq!(
        after["state"]["continuityReceipts"][1]["adoption"]["account"],
        "reviewed"
    );
    drop(client);
    tx.send(()).unwrap();
    serving.await.unwrap();
}
