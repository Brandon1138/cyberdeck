//! Host-only test for subscription push delivery and connection isolation.
use super::*;
use crate::jsjson;
use crate::{
    protocol::ServerFrame,
    server::{BrokerServer, ShutdownReason},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{Duration, timeout},
};

async fn read(reader: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    jsjson::parse(&line).unwrap()
}

async fn rpc(reader: &mut BufReader<UnixStream>, method: &str, params: Value) -> Value {
    let request = json!({"type":"request","id":1,"method":method,"params":params});
    reader
        .get_mut()
        .write_all(format!("{}\n", jsjson::stringify(&request).unwrap()).as_bytes())
        .await
        .unwrap();
    let response = read(reader).await;
    assert_eq!(response["ok"], true, "{response}");
    response["result"].clone()
}

#[tokio::test]
async fn socket_subscription_pushes_and_retained_base_are_connection_local() {
    let dir = tempfile::Builder::new()
        .prefix("cd-r3a")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = dir.path().join("broker.sock");
    let ctx = Arc::new(ReadContext {
        state_dir: dir.path().join("seed"),
    });
    let sessions = Arc::new(Sessions::open(ctx).unwrap());
    let status = sessions.clone();
    let mut registry = MethodRegistry::broker(Some(64), move || status.active_workers());
    register_loaded(&mut registry, sessions.clone());
    let mut server = BrokerServer::bind(&socket, registry).await.unwrap();
    let task = tokio::spawn(async move {
        let reason = server.serve_until(std::future::pending()).await.unwrap();
        assert_eq!(reason, ShutdownReason::Request);
        server.close().await.unwrap();
    });
    let mut a = BufReader::new(UnixStream::connect(&socket).await.unwrap());
    let mut b = BufReader::new(UnixStream::connect(&socket).await.unwrap());
    let version = rpc(&mut a, "fleet.snapshot", json!({})).await["version"].clone();
    let params = json!({"version":version});
    assert_eq!(
        rpc(&mut a, "fleet.snapshot", params.clone()).await["kind"],
        "unchanged"
    );
    assert_eq!(rpc(&mut b, "fleet.snapshot", params).await["kind"], "full");
    let schema = json!({"schemaVersion":1});
    rpc(&mut a, "fleet.subscribe", json!({})).await;
    rpc(&mut b, "local.worker.v1.subscribe", schema.clone()).await;
    sessions.session_updated();
    assert_eq!(read(&mut a).await, json!(ServerFrame::FleetInvalidated));
    let local = read(&mut b).await;
    assert_eq!(local["type"], "local-worker-telemetry");
    assert_eq!(local["snapshot"]["cursor"], 1);
    rpc(&mut b, "local.worker.v1.unsubscribe", schema).await;
    drop(a);
    sessions.session_updated();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        rpc(&mut b, "broker.shutdown", json!({})).await["shuttingDown"],
        true
    );
    drop(b);
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(!socket.exists());
}

#[tokio::test]
async fn socket_successful_fleet_write_invalidates_the_other_connection() {
    let dir = tempfile::Builder::new()
        .prefix("cd-p2")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = dir.path().join("broker.sock");
    let mut registry = MethodRegistry::broker(None, || 0);
    register(
        &mut registry,
        Arc::new(ReadContext {
            state_dir: dir.path().join("state"),
        }),
    );
    let mut server = BrokerServer::bind(&socket, registry).await.unwrap();
    let task = tokio::spawn(async move {
        let reason = server.serve_until(std::future::pending()).await.unwrap();
        assert_eq!(reason, ShutdownReason::Request);
        server.close().await.unwrap();
    });
    let mut a = BufReader::new(UnixStream::connect(&socket).await.unwrap());
    let mut b = BufReader::new(UnixStream::connect(&socket).await.unwrap());
    rpc(&mut a, "fleet.subscribe", json!({})).await;
    assert_eq!(rpc(&mut a, "fleet.nvimLayout", json!({})).await, true);
    assert_eq!(
        rpc(&mut b, "fleet.nvimLayout.set", json!({"enabled":false})).await,
        json!({"saved":true})
    );
    assert_eq!(read(&mut a).await, json!(ServerFrame::FleetInvalidated));
    assert_eq!(rpc(&mut a, "fleet.nvimLayout", json!({})).await, false);
    rpc(&mut b, "broker.shutdown", json!({})).await;
    drop((a, b));
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}
