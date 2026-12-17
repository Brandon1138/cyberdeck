use super::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader, duplex};
use tokio::sync::{Notify, Semaphore};
use tokio::time::{Duration, timeout};

#[tokio::test]
async fn pipeline_waits_for_capacity_before_admitting_another_request() {
    let mut registry = MethodRegistry::broker(Some(64), || 0);
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (signal, gate) = (started.clone(), release.clone());
    registry.register("block", move |_, _| {
        let gate = gate.clone();
        signal.add_permits(1);
        async move {
            gate.acquire().await.unwrap().forget();
            Ok(Value::Null)
        }
    });
    let (mut client, server) = duplex(16 * 1024);
    let (tx, _shutdown) = mpsc::channel(1);
    let (_drain, rx) = watch::channel(());
    let task = tokio::spawn(serve(server, Arc::new(registry), tx, rx));
    timeout(Duration::from_secs(2), async {
        for id in 0..=MAX_IN_FLIGHT {
            let request = json!({"type":"request","id":id,"method":"block","params":null});
            client
                .write_all(&encode_frame(&request).unwrap())
                .await
                .unwrap();
        }
        client.shutdown().await.unwrap();
        started
            .acquire_many(MAX_IN_FLIGHT as u32)
            .await
            .unwrap()
            .forget();
        tokio::task::yield_now().await;
        assert_eq!(started.available_permits(), 0);
        release.add_permits(1);
        started.acquire().await.unwrap().forget();
        release.add_permits(MAX_IN_FLIGHT);
        task.await.unwrap().unwrap();
        let mut replies = BufReader::new(client).lines();
        for _ in 0..=MAX_IN_FLIGHT {
            assert!(replies.next_line().await.unwrap().is_some());
        }
        assert!(replies.next_line().await.unwrap().is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn concurrent_replies_pushes_and_shutdown_share_one_writer() {
    let mut registry = MethodRegistry::broker(Some(64), || 0);
    let release = Arc::new(Notify::new());
    let wait = release.clone();
    registry.register(
        "wait",
        move |_, params: Box<serde_json::value::RawValue>| {
            let wait = wait.clone();
            async move {
                wait.notified().await;
                Ok(serde_json::from_str(params.get()).unwrap())
            }
        },
    );
    registry.register("subscribe", |connection: Connection, _| async move {
        connection.try_push(ServerFrame::FleetInvalidated).unwrap();
        Ok(json!({"subscribed": true}))
    });
    let (client, server) = duplex(1024);
    let (tx, mut shutdown) = mpsc::channel(1);
    let (_drain, rx) = watch::channel(());
    let task = tokio::spawn(serve(server, Arc::new(registry), tx, rx));
    // A pending request cannot block a subsequent fast one.
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    timeout(Duration::from_secs(2), async {
        write
            .write_all(
                concat!(
                    "{\"type\":\"request\",\"id\":12,\"method\":\"wait\",\"params\":42}\n",
                    "{\"type\":\"request\",\"id\":1,\"method\":\"subscribe\",\"params\":{}}\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let reply: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            reply,
            json!({"type":"response","id":1,"ok":true,"result":{"subscribed":true}})
        );
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            r#"{"type":"fleet-invalidated"}"#
        );
        release.notify_one();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            r#"{"type":"response","id":12,"ok":true,"result":42}"#
        );
        write
            .write_all(
                b"{\"type\":\"request\",\"id\":80,\"method\":\"broker.shutdown\",\"params\":{}}\n",
            )
            .await
            .unwrap();
        assert_eq!(shutdown.recv().await, Some(()));
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            r#"{"type":"response","id":80,"ok":true,"result":{"shuttingDown":true}}"#
        );
        assert!(lines.next_line().await.unwrap().is_none());
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn drain_flushes_dispatched_reply_and_ignores_partial_input() {
    let mut registry = MethodRegistry::broker(Some(64), || 0);
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (signal, gate) = (started.clone(), release.clone());
    registry.register("slow", move |_, _| {
        signal.notify_one();
        let gate = gate.clone();
        async move {
            gate.notified().await;
            Ok(json!(1))
        }
    });
    let (mut client, server) = duplex(1024);
    let (tx, _shutdown) = mpsc::channel(1);
    let (drain, rx) = watch::channel(());
    let task = tokio::spawn(serve(server, Arc::new(registry), tx, rx));
    timeout(Duration::from_secs(2), async {
        client
            .write_all(b"{\"type\":\"request\",\"id\":5,\"method\":\"slow\",\"params\":{}}\n{")
            .await
            .unwrap();
        started.notified().await;
        drain.send(()).unwrap();
        release.notify_one();
        let mut lines = BufReader::new(client).lines();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            r#"{"type":"response","id":5,"ok":true,"result":1}"#
        );
        assert!(lines.next_line().await.unwrap().is_none());
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

fn request(id: u64, method: &str, params: &str) -> String {
    format!("{{\"type\":\"request\",\"id\":{id},\"method\":\"{method}\",\"params\":{params}}}\n")
}

async fn single_write(batch: &str, stop: bool) -> Vec<Value> {
    let (mut client, server) = duplex(64 * 1024);
    let (tx, mut shutdown) = mpsc::channel(1);
    let (_drain, rx) = watch::channel(());
    let registry = Arc::new(MethodRegistry::broker(Some(64), || 0));
    let task = tokio::spawn(serve(server, registry, tx, rx));
    timeout(Duration::from_secs(5), async {
        client.write_all(batch.as_bytes()).await.unwrap();
        if !stop {
            client.shutdown().await.unwrap();
        }
        let mut lines = BufReader::new(client).lines();
        let mut replies = Vec::new();
        // For shutdown the peer must see EOF even without half-closing first.
        while let Some(line) = lines.next_line().await.unwrap() {
            replies.push(serde_json::from_str(&line).unwrap());
        }
        task.await.unwrap().unwrap();
        assert_eq!(shutdown.recv().await, stop.then_some(()));
        assert_eq!(shutdown.recv().await, None);
        replies
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn shutdown_then_status_acknowledges_both_before_eof() {
    let batch = request(4, "broker.shutdown", "{}") + &request(5, "broker.status", "{}");
    let replies = single_write(&batch, true).await;
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0],
        json!({"type":"response","id":4,"ok":true,"result":{"shuttingDown":true}})
    );
    assert_eq!(replies[1]["id"], 5);
    assert_eq!(replies[1]["result"]["healthy"], true);
}

#[tokio::test]
async fn unknown_method_precedes_async_status_then_eof() {
    let batch = request(1, "broker.status", "{}") + &request(2, "no.such", "{}");
    let replies = single_write(&batch, false).await;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], 2);
    assert_eq!(replies[0]["error"]["code"], "METHOD_NOT_FOUND");
    assert_eq!(replies[1]["id"], 1);
    assert_eq!(replies[1]["ok"], true);
}

#[tokio::test]
async fn malformed_line_precedes_async_status_then_eof() {
    let batch = request(1, "broker.status", "{}") + "not-json\n";
    let replies = single_write(&batch, false).await;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["code"], "INVALID_FRAME");
    assert_eq!(replies[1]["id"], 1);
    assert_eq!(replies[1]["ok"], true);
}

#[tokio::test]
async fn shutdown_drains_the_complete_batch_across_admission_windows() {
    let mut batch = request(0, "broker.shutdown", "null");
    let count = 2 * MAX_IN_FLIGHT as u64 + 1;
    for id in 1..=count {
        batch.push_str(&request(id, "broker.status", "null"));
    }
    batch.push_str("{\"type\":");
    let replies = single_write(&batch, true).await;
    assert_eq!(replies.len(), 1 + count as usize);
    for (id, reply) in replies.iter().enumerate() {
        assert_eq!(reply["id"], id);
        assert_eq!(reply["ok"], true);
    }
}

#[tokio::test]
async fn raw_status_oracle_dispatches_through_the_server() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../../tests/fixtures/raw-status.json")).unwrap();
    let mut batch = String::new();
    for case in &cases {
        let line = case["line"].as_str().unwrap();
        let ClientFrame::Request(frame) = JsonlDecoder::parse(line.as_bytes()).unwrap() else {
            panic!("expected request");
        };
        assert_eq!(frame.params.get(), case["params"]);
        batch.push_str(line);
        batch.push('\n');
    }
    let replies = single_write(&batch, false).await;
    assert_eq!(replies.len(), cases.len());
    for (reply, case) in replies.iter().zip(&cases) {
        assert_eq!(reply["id"], case["id"]);
        assert_eq!(reply["result"]["healthy"], true);
    }
}

#[tokio::test]
async fn very_deep_params_and_extensions_are_scanned_iteratively() {
    let nested = format!("{}0{}", "[".repeat(65_536), "]".repeat(65_536));
    let batch = format!(
        "{{\"extra\":{nested},\"type\":\"request\",\"id\":1,\"method\":\"broker.status\",\"params\":{nested}}}\n"
    );
    let replies = single_write(&batch, false).await;
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(replies[0]["ok"], true);
}

#[tokio::test]
async fn dense_arrays_and_large_strings_retain_only_raw_bytes_and_allow_status() {
    for dense in [true, false] {
        let params = if dense {
            format!("[{}0]", "0,".repeat(65_535))
        } else {
            format!("\"{}\"", "x".repeat(32 * 1024 * 1024))
        };
        let batch = request(6, "broker.status", &params);
        let size = params.len();
        drop(params);
        let ClientFrame::Request(frame) = JsonlDecoder::parse(batch.as_bytes()).unwrap() else {
            panic!("expected request");
        };
        // RawValue is a dynamically sized str. Its owned allocation is the
        // complete payload, with no Value for every element of the array.
        assert_eq!(std::mem::size_of_val(frame.params.as_ref()), size);
        drop(frame);

        let (mut sender, server) = duplex(64 * 1024);
        let (tx, _shutdown) = mpsc::channel(1);
        let (_drain, rx) = watch::channel(());
        let registry = Arc::new(MethodRegistry::broker(Some(64), || 0));
        let task = tokio::spawn(serve(server, registry, tx, rx));
        timeout(Duration::from_secs(10), async {
            sender.write_all(batch.as_bytes()).await.unwrap();
            sender.shutdown().await.unwrap();
            tokio::task::yield_now().await;
            let start = std::time::Instant::now();
            let probe = request(7, "broker.status", "null");
            let replies = timeout(Duration::from_secs(1), single_write(&probe, false))
                .await
                .unwrap();
            assert_eq!(replies[0]["id"], 7);
            assert_eq!(replies[0]["ok"], true);
            eprintln!(
                "status probe during {size}-byte payload: {:?}",
                start.elapsed()
            );
            let mut reader = BufReader::new(sender).lines();
            let reply: Value =
                serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(reply["id"], 6);
            assert_eq!(reply["ok"], true);
            assert!(reader.next_line().await.unwrap().is_none());
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn shutdown_signal_waits_until_the_second_reply_is_written() {
    use tokio::io::AsyncReadExt;
    let batch = request(4, "broker.shutdown", "{}") + &request(5, "broker.status", "{}");
    // Enough capacity for both requests but only part of the second reply.
    let (mut client, server) = duplex(batch.len());
    let (tx, mut shutdown) = mpsc::channel(1);
    let (_drain, rx) = watch::channel(());
    let registry = Arc::new(MethodRegistry::broker(Some(64), || 0));
    let task = tokio::spawn(serve(server, registry, tx, rx));
    timeout(Duration::from_secs(2), async {
        client.write_all(batch.as_bytes()).await.unwrap();
        let mut bytes = vec![0; batch.len()];
        client.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes.iter().filter(|b| **b == b'\n').count(), 1);
        assert!(matches!(
            shutdown.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        client.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes.iter().filter(|b| **b == b'\n').count(), 2);
        assert_eq!(shutdown.recv().await, Some(()));
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn malformed_frame_then_rejected_routes_then_ready_results() {
    let batch = request(1, "broker.status", "{}")
        + &request(2, "no.such", "{}")
        + "not-json\n"
        + &request(3, "no.such", "{}");
    let replies = single_write(&batch, false).await;
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[0]["code"], "INVALID_FRAME");
    assert_eq!(replies[1]["id"], 2);
    assert_eq!(replies[2]["id"], 3);
    assert_eq!(replies[3]["id"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_frames_are_silent_only_for_the_attached_controller() {
    use crate::{
        jsjson,
        methods::session_io::tests::{registry, start},
    };
    for live in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry(home.path(), live));
        let (control, _rx) = Connection::new();
        let id = if live {
            start(home.path(), &reg, &control).await
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let (client, server) = duplex(16 * 1024);
        let (tx, _shutdown) = mpsc::channel(1);
        let (_drain, rx) = watch::channel(());
        let task = tokio::spawn(serve(server, reg.clone(), tx, rx));
        let (reader, mut writer) = tokio::io::split(client);
        let mut lines = BufReader::new(reader).lines();
        let send = |frame: Value| jsjson::stringify(&frame).unwrap() + "\n";
        let input = send(json!({"type":"input","sessionId":id,"data":"aGk="}));
        let resize = send(json!({"type":"resize","sessionId":id,"cols":99,"rows":35}));
        let detach = send(json!({"type":"detach","sessionId":id}));
        let status = send(json!({"type":"request","id":9,"method":"broker.status","params":{}}));
        timeout(Duration::from_secs(8), async {
            macro_rules! next {
                () => {
                    jsjson::parse(&lines.next_line().await.unwrap().unwrap()).unwrap()
                };
            }
            let refused = json!({"type":"protocol-error","code":"INVALID_FRAME",
                "message":"Watch clients are read-only"});
            for raw in [&input, &resize] {
                writer.write_all(raw.as_bytes()).await.unwrap();
                assert_eq!(next!(), refused);
            }
            if live {
                let attach = send(json!({"type":"request","id":1,"method":"session.attach",
                    "params":{"sessionId":id,"detachIdentity":"operator"}}));
                writer.write_all(attach.as_bytes()).await.unwrap();
                assert_eq!(next!()["ok"], true);
                writer
                    .write_all(format!("{resize}{input}").as_bytes())
                    .await
                    .unwrap();
                assert_eq!(
                    next!(),
                    json!({"type":"output","sessionId":id,"data":"aGk="})
                );
                writer
                    .write_all(format!("{detach}{input}{status}").as_bytes())
                    .await
                    .unwrap();
                assert_eq!(next!(), refused);
                assert!(!home.path().join("ui/fleet-detaches.jsonl").exists());
            } else {
                writer
                    .write_all(format!("{detach}{status}").as_bytes())
                    .await
                    .unwrap();
                let missing = json!({"type":"protocol-error","code":"SESSION_NOT_FOUND",
                    "message":format!("Session {id} was not found")});
                assert_eq!(next!(), missing);
            }
            assert_eq!(next!()["id"], 9);
            writer.shutdown().await.unwrap();
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
        if let Some(core) = reg.sessions() {
            core.shutdown().await.unwrap();
        }
    }
}
