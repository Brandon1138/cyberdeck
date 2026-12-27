use super::*;

#[tokio::test]
async fn socket_coordination_mutations_and_acknowledgement_replay() {
    socket_replay(false).await;
}

#[tokio::test]
async fn sqlite_socket_coordination_mutations_and_acknowledgement_replay() {
    socket_replay(true).await;
}

async fn socket_replay(sqlite: bool) {
    use crate::server::{BrokerServer, ShutdownReason};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixStream,
    };
    let temp = tempfile::Builder::new()
        .prefix("cd-p2-coord-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path();
    let paths = AppPaths {
        app_state_directory: root.into(),
        broker_socket_path: root.join("test.sock"),
    };
    let folder = root.join("orchestration");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("bindings.jsonl"), BINDINGS).unwrap();
    let data = cases();
    let ack = array(&data["steps"])
        .iter()
        .find(|s| s["params"].get("acknowledgeHandoffIds").is_some())
        .unwrap();
    fs::write(root.join(LOG), prefix(num(&ack["lines"]) as usize - 1)).unwrap();
    if sqlite {
        for dir in [root, folder.as_path()] {
            store::files::ensure_private_directory(dir).unwrap();
        }
        fs::set_permissions(root.join(LOG), fs::Permissions::from_mode(0o600)).unwrap();
        store::coordination_write::sqlite::transition(root, "activate").unwrap();
    }
    projection::pending(&Service::startup(root), MANUAL);
    let registry = MethodRegistry::for_state_mode(&paths, None, true).unwrap();
    let server = BrokerServer::bind(&paths.broker_socket_path, registry)
        .await
        .unwrap();
    let task = tokio::spawn(async move {
        let mut server = server;
        let reason = server.serve_until(std::future::pending()).await.unwrap();
        assert_eq!(reason, ShutdownReason::Request);
        server.close().await.unwrap();
    });
    let mut stream = BufReader::new(
        UnixStream::connect(&paths.broker_socket_path)
            .await
            .unwrap(),
    );
    let request = json!({"actorSessionId":PEER,"workerId":WORKER,"scope":"worker","action":"acquire","reason":"recover","mutationId":"socket-lease"});
    for (i, (method, params)) in [
        ("agent.notifications.peek", json!({"actorSessionId": PEER})),
        (EVENTS, json!({"actorSessionId":PEER, "workerId":MANUAL})),
        (EVENTS, ack["params"].clone()),
        ("agent.notifications.peek", json!({"actorSessionId": PEER})),
        (EVENTS, ack["params"].clone()),
        (LEASE, request.clone()),
        (LEASE, request),
        (SUBMIT, json!({})),
        (HANDOFF, first_handoff()),
        ("broker.shutdown", json!({})),
    ]
    .into_iter()
    .enumerate()
    {
        let frame = json!({"type":"request","id":i+1,"method":method,"params":params});
        let line = jsjson::stringify(&frame).unwrap() + "\n";
        stream.write_all(line.as_bytes()).await.unwrap();
        let mut reply = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            stream.read_line(&mut reply),
        )
        .await
        .unwrap()
        .unwrap();
        let response = jsjson::document(&reply).unwrap();
        let result = &response["result"];
        if method == EVENTS {
            assert_eq!(result["state"][0]["pendingCheckpoints"], 1);
        }
        match i {
            1 => assert_eq!(
                result["handoffs"][0]["handoffId"],
                ack["params"]["acknowledgeHandoffIds"][0]
            ),
            2 | 4 => assert_eq!(
                result["acknowledgedHandoffIds"],
                ack["params"]["acknowledgeHandoffIds"]
            ),
            5 | 6 => assert_eq!(result["idempotentReplay"], i == 6),
            7 => assert_eq!(response["error"]["code"], "INVALID_REQUEST"),
            8 => assert_eq!(response["error"]["code"], "RECIPIENT_NOT_LIVE"),
            _ => assert_eq!(response["ok"], true),
        }
    }
    drop(stream);
    task.await.unwrap();
}
