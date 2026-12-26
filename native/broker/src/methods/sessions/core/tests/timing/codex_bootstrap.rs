//! A new Codex conversation has no log until its first turn. Its title still
//! spins while tools load. Synthetic app-server on a throwaway Unix socket.
use super::*;
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::{accept_async, tungstenite::Message};

const OPEN: &str = "\x1b[2J\x1b[H› \x1b[2mAsk Codex to do anything\x1b[22m\r\n────────────────\r\n  GPT-6.3 Astra persistent · /Users/x\r\n  ← for agents · ? for shortcuts";
const SPIN: &str = "\x1b]0;⠋ x\x07";
const STILL: &str = "\x1b]0;x\x07";
const REPAINT: &str = "\x1b[?2026h\x1b[39m\x1b[49m\x1b[0m\x1b[1;3H\x1b[?25h\x1b[?2026l";

fn app_server(home: &Path, thread: Arc<Mutex<Value>>) -> tokio::task::JoinHandle<()> {
    let dir = home.join("app-server-control");
    fs::create_dir_all(&dir).unwrap();
    let server = tokio::net::UnixListener::bind(dir.join("app-server-control.sock")).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = server.accept().await {
            let Ok(mut ws) = accept_async(stream).await else {
                continue;
            };
            while let Some(Ok(Message::Text(frame))) = ws.next().await {
                let frame = jsjson::parse(&frame).unwrap();
                let result = match text(&frame["method"]) {
                    "initialize" => json!({}),
                    "thread/read" => json!({"thread":thread.lock().clone()}),
                    _ => continue,
                };
                let reply = json!({"id":frame["id"],"result":result});
                let reply = Message::text(jsjson::stringify(&reply).unwrap());
                if ws.send(reply).await.is_err() {
                    break;
                }
            }
        }
    })
}

#[tokio::test]
async fn tool_loading_spinner_in_an_unused_conversation_is_not_an_unfinished_turn() {
    let dir = tempfile::Builder::new()
        .prefix("cd-b")
        .tempdir_in("/tmp")
        .unwrap();
    let root = dir.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let live = core.registry();
    let home = core
        .provider_root("codex")
        .parent()
        .unwrap()
        .join("cyberdeck-orchestrator");
    let mut row = retained(root);
    for (key, value) in [
        ("provider", json!("codex")),
        ("kind", json!("orchestrator")),
        ("codexActorMarker", json!(true)),
        ("generation", json!(1)),
        ("createdAt", json!(now())),
    ] {
        row[key] = value;
    }
    row["launchRecord"]["mode"] = "launch".into();
    remove(&mut row, "initialInstructionId");
    let id = text(&row["id"]).to_owned();
    let thread = Arc::new(Mutex::new(
        json!({"id":"native","cwd":row["cwd"],"preview":"earlier work",
        "status":{"type":"idle"},"canAcceptDirectInput":true,"forkedFromId":null,"ephemeral":false,
        "createdAt":2,"updatedAt":2,"path":null}),
    ));
    let server = app_server(&home, thread.clone());
    let receipts = home.join("cyberdeck-bootstrap");
    fs::create_dir_all(&receipts).unwrap();
    let receipt =
        json!({"actorSessionId":id,"nativeSessionId":"native","cwd":row["cwd"],"createdAt":now()});
    fs::write(
        receipts.join(format!("{id}.json")),
        jsjson::stringify(&receipt).unwrap(),
    )
    .unwrap();

    let session = live.insert(row, true).unwrap();
    let handle = Arc::new(Terminal::default());
    live.adopt(&id, handle.clone()).unwrap();
    live.finish_initialization(&id, true).unwrap();
    live.persist(&session).await.unwrap();
    handle.emit(OPEN);
    handle.emit(SPIN);
    assert_eq!(session.lock().activity, ProviderTerminalActivity::Working);
    assert_eq!(session.lock().record["attentionState"], "working");
    // A conversation that is in use keeps waiting for its own evidence.
    handle.emit(STILL);
    until(|| session.lock().reservation_floor == 1).await;
    handle.emit(REPAINT);
    assert!(!live.ready_for_instruction(&id).await.unwrap());
    assert_eq!(session.lock().reservation_floor, 1);

    // Work after the proof keeps the hold, even in an unused conversation.
    thread.lock()["preview"] = "".into();
    handle.emit(SPIN);
    assert!(!live.ready_for_instruction(&id).await.unwrap());
    assert_eq!(core.worker_truth(&id).unwrap()["state"], "working");

    handle.emit(STILL);
    sleep(Duration::from_millis(250)).await;
    handle.emit(REPAINT);
    assert!(live.ready_for_instruction(&id).await.unwrap());
    let truth = core.worker_truth(&id).unwrap();
    assert_eq!(truth["state"], "idle", "{truth}");
    assert_eq!(truth["completedTurns"], 0);
    assert_eq!(session.lock().reservation_floor, 0);
    assert!(session.lock().record["attentionState"].is_null());
    assert_eq!(core.ledger(&id).unwrap()["completedTurns"], 0);
    assert!(handle.writes.lock().is_empty());

    handle.emit(SPIN);
    assert!(!live.ready_for_instruction(&id).await.unwrap());
    handle.exit();
    exited(live, &id).await;
    server.abort();
    core.shutdown().await.unwrap();
}
