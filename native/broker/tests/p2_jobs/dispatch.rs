//! Exercise the real writable registry and connection without a host socket.
use super::*;
use crate::{
    jsjson,
    paths::AppPaths,
    protocol::{MethodResult, RequestFrame},
};
use serde_json::{Value, json, value::RawValue};
use std::{fs, path::Path, time::Duration};
use tokio::io::AsyncReadExt;

fn seed(root: &Path, source: &str) -> Value {
    let fixture = jsjson::parse(&source.replace("$STATE", root.to_str().unwrap())).unwrap();
    for row in fixture["before"].as_array().unwrap() {
        let path = root.join(row["path"].as_str().unwrap());
        if let Some(body) = row["body"].as_str() {
            fs::write(path, body).unwrap()
        } else {
            fs::create_dir(path).unwrap()
        }
    }
    fixture
}
fn registry(root: &Path, writable: bool) -> MethodRegistry {
    MethodRegistry::for_state_mode(
        &AppPaths {
            app_state_directory: root.into(),
            broker_socket_path: root.join("unused"),
        },
        None,
        writable,
    )
    .unwrap()
}
async fn call(
    registry: &MethodRegistry,
    client: &Connection,
    method: &str,
    params: &Value,
) -> MethodResult {
    let frame = ClientFrame::Request(RequestFrame {
        id: 1,
        method: method.into(),
        params: RawValue::from_string(jsjson::stringify(params).unwrap()).unwrap(),
    });
    let ServerFrame::Response { outcome, .. } = registry.dispatch(client, frame).await else {
        panic!("expected response")
    };
    outcome
}

#[tokio::test]
async fn one_batch_report_ack_and_reads_follow_wire_order() {
    let tmp = tempfile::tempdir().unwrap();
    let mut f = seed(tmp.path(), include_str!("../oracles/p2-jobs/jobs.json"));
    let registry = registry(tmp.path(), true);
    let params = f["calls"][5]["params"].clone();
    let (context, _events) = Connection::new();
    // Start recovery before dispatching the dependent batch.
    assert_eq!(
        call(&registry, &context, "job.acknowledgeReport", &params)
            .await
            .unwrap_err()
            .code,
        "JOB_NOT_FOUND"
    );
    let report = &mut f["calls"][3]["params"];
    report["report"]["result"]["summary"] = "🦀".repeat(14500).into();
    let mut batch = Vec::new();
    for (id, (method, p)) in [
        ("job.report", &*report),
        ("job.get", &params),
        ("job.acknowledgeReport", &params),
        ("job.reportBacks", &json!({})),
    ]
    .into_iter()
    .enumerate()
    {
        let frame = json!({"type":"request","id":id+1,"method":method,"params":p});
        batch.extend(encode_frame(&frame).unwrap());
    }
    assert!(batch.len() < READ_SIZE);
    let (mut client, server) = tokio::io::duplex(READ_SIZE);
    client.write_all(&batch).await.unwrap();
    client.shutdown().await.unwrap();
    let (tx, _shutdown) = mpsc::channel(1);
    let (_drain, rx) = watch::channel(());
    let task = tokio::spawn(serve(server, Arc::new(registry), tx, rx));
    let mut replies = String::new();
    timeout(Duration::from_secs(30), client.read_to_string(&mut replies))
        .await
        .unwrap()
        .unwrap();
    task.await.unwrap().unwrap();
    let mut results = std::collections::HashMap::new();
    for line in replies.lines() {
        let mut frame = jsjson::parse(line).unwrap();
        assert_eq!(frame["ok"], true, "{}", frame["error"]);
        results.insert(frame["id"].as_u64().unwrap(), frame["result"].take());
    }
    assert_eq!(results[&1]["status"], "settled");
    assert_eq!(results[&2]["reportBack"]["state"], "pending");
    assert_eq!(results[&3]["state"], "delivered");
    assert_eq!(results[&4][0]["state"], "delivered");
    let rows = fs::read_to_string(tmp.path().join("control-plane/jobs.jsonl")).unwrap();
    assert_eq!(
        jsjson::parse(rows.lines().last().unwrap()).unwrap()["state"]["reportBack"]["state"],
        "delivered"
    );
}

#[tokio::test]
async fn workflow_create_invalidates_only_subscribed_fleet_clients() {
    let tmp = tempfile::tempdir().unwrap();
    let f = seed(
        tmp.path(),
        include_str!("../oracles/p2-jobs/workflows.json"),
    );
    let registry = registry(tmp.path(), true);
    let (owner, mut silent) = Connection::new();
    let (watcher, mut events) = Connection::new();
    let (second, mut others) = Connection::new();
    for client in [&watcher, &second] {
        call(&registry, client, "fleet.subscribe", &json!({}))
            .await
            .unwrap();
    }
    call(
        &registry,
        &watcher,
        "local.worker.v1.subscribe",
        &json!({"schemaVersion":1}),
    )
    .await
    .unwrap();
    let create = &f["calls"][0]["params"];
    let result = call(&registry, &owner, "agent.workflow.create", create)
        .await
        .unwrap();
    for rx in [&mut events, &mut others] {
        assert_eq!(
            timeout(Duration::from_secs(5), rx.recv()).await.unwrap(),
            Some(ServerFrame::FleetInvalidated)
        );
    }
    assert!(silent.try_recv().is_err());
    let cancel = json!({"actorSessionId":create["actorSessionId"],"runId":result["id"]});
    for method in ["agent.workflow.cancel", "workflow.cancel"] {
        call(&registry, &owner, method, &cancel).await.unwrap();
    }
    assert!(
        call(
            &registry,
            &owner,
            "agent.workflow.create",
            &f["calls"][6]["params"]
        )
        .await
        .is_err()
    );
    assert!(
        timeout(Duration::from_millis(300), events.recv())
            .await
            .is_err()
    );
    assert!(others.try_recv().is_err());
    call(&registry, &watcher, "fleet.unsubscribe", &json!({}))
        .await
        .unwrap();
    call(&registry, &owner, "agent.workflow.create", create)
        .await
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), others.recv())
            .await
            .unwrap(),
        Some(ServerFrame::FleetInvalidated)
    );
    assert!(
        timeout(Duration::from_millis(250), events.recv())
            .await
            .is_err()
    );
}

async fn oracle(source: &str, writable: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let f = seed(&root, source);
    let registry = registry(&root, writable);
    let (client, _events) = Connection::new();
    for c in f["calls"].as_array().unwrap() {
        let method = c["method"].as_str().unwrap();
        if !writable && method != "workflow.list" {
            continue;
        }
        match call(&registry, &client, method, &c["params"]).await {
            Ok(v) => assert_eq!(
                jsjson::stringify(&v).unwrap(),
                jsjson::stringify(&c["result"]).unwrap(),
                "{method}"
            ),
            Err(e) => assert_eq!(
                json!({"code":e.code,"message":e.message}),
                c["error"],
                "{method}"
            ),
        }
    }
}
#[tokio::test]
async fn declarations_before_and_after_first_write() {
    oracle(include_str!("../oracles/p2-jobs/versions.json"), true).await;
}
#[tokio::test]
async fn workflow_directory_errors_match_node() {
    for writable in [true, false] {
        oracle(
            include_str!("../oracles/p2-jobs/workflow_io.json"),
            writable,
        )
        .await;
    }
}
