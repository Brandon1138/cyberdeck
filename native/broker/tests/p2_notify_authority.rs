//! Failure boundaries use only temporary state. The final transport test runs
//! on a host allowed to bind a private Unix listener.
use cyberdeck_broker::{
    jsjson,
    methods::{
        agents,
        notify::{Feed, Runtime},
    },
    projection::context::ReadContext,
    server::{BrokerServer, MethodRegistry, ShutdownReason},
    store::{InstructionStore, OrchestratorNotificationStore as Inbox, notifications::Stamps},
};
use serde_json::{Value, json, value::RawValue};
use std::{fs, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};

const ACTOR: &str = "00000000-0000-4000-8000-000000000003";
const WORKER: &str = "00000000-0000-4000-8000-000000000001";
const LOG: &str = "orchestration/orchestrator-notifications-v1.jsonl";
const CID: &str = "orchestrator:fleet";

fn state(root: &Path) {
    let seed = jsjson::document(include_str!("oracles/p2-notify/expected.json")).unwrap();
    for (name, file) in seed["seed"].as_object().unwrap() {
        if let Some(body) = file["body"].as_str() {
            let dest = root.join(name);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(dest, jsjson::node_utf8(body).as_bytes()).unwrap();
        }
    }
}

struct Reuse;
impl Runtime for Reuse {}
impl Stamps for Reuse {
    fn id(&self) -> String {
        "00000000-0000-4000-8000-000000000202".into()
    }
    fn now(&self) -> String {
        "2026-12-15T00:00:00.000Z".into()
    }
}
async fn configure(feed: Arc<Feed>) -> cyberdeck_broker::protocol::MethodResult {
    let p = json!({"actorSessionId":ACTOR,"policy":{"quietMinutes":3}});
    feed.dispatch(
        "agent.notifications.configure",
        RawValue::from_string(jsjson::stringify(&p).unwrap()).unwrap(),
    )
    .await
}

#[tokio::test]
async fn validation_failure_leaves_torn_suffix_untouched_and_a_retry_repairs_it() {
    let root = tempfile::tempdir().unwrap();
    state(root.path());
    let path = root.path().join(LOG);
    let initial = fs::read(&path).unwrap();
    let feed = Feed::with_ports(root.path(), Arc::new(Reuse), Arc::new(Reuse));
    assert_eq!(
        configure(Arc::new(feed)).await.unwrap_err().code,
        "DUPLICATE_RECORD_ID"
    );
    assert_eq!(fs::read(&path).unwrap(), initial);
    let mut broken = initial;
    broken.push(b'\n');
    fs::write(&path, &broken).unwrap();
    let feed = Arc::new(Feed::open(root.path()));
    assert_eq!(
        configure(feed.clone()).await.unwrap_err().code,
        "STORE_CORRUPT"
    );
    assert_eq!(fs::read(&path).unwrap(), broken);
    broken.pop();
    // A malformed byte before a valid LF changes the Node decoded byte count.
    // The writer must truncate precisely at the physical LF.
    let index = broken.windows(5).position(|w| w == b"first").unwrap();
    broken[index] = 0xff;
    fs::write(&path, broken).unwrap();
    configure(feed).await.unwrap();
    let inbox = Inbox::load(root.path()).unwrap();
    assert_eq!(inbox.boundary.tail_bytes, 0);
    assert_eq!(inbox.boundary.lines, 4);
    assert_eq!(inbox.policy(CID)["quietMinutes"], 3);
    assert_eq!(
        inbox.list_pending(CID, 0, 1, None, None)[0]["summary"],
        "�irst"
    );
}

#[test]
fn retry_after_an_unrecorded_delivery_preserves_the_original_attempt() {
    let root = tempfile::tempdir().unwrap();
    state(root.path());
    let feed = Feed::open(root.path());
    let id = "00000000-0000-4000-8000-000000000042";
    let at = "2026-12-15T01:02:03.000Z";
    feed.revise_instruction(id, |row| {
        row["deliveryAttemptAt"] = json!(at);
        Ok(true)
    })
    .unwrap();
    let restarted = Feed::open(root.path());
    let receipt = restarted.flush_instructions(ACTOR).unwrap();
    assert_eq!(receipt[0]["holdReason"], "delivery-outcome-unknown");
    assert_eq!(receipt[0]["deliveryAttemptAt"], at);
    let mut store = InstructionStore::new(root.path());
    assert_eq!(store.get(id).unwrap().unwrap(), receipt[0]);
    restarted
        .instruction_state(
            &json!({"state":"completed","sessionId":WORKER,"instructionId":id,"turn":1,"at":at}),
        )
        .unwrap();
    assert_eq!(store.get(id).unwrap().unwrap(), receipt[0]);
}

#[test]
fn registry_reserves_the_feed_methods_once_for_both_modes() {
    let root = tempfile::tempdir().unwrap();
    state(root.path());
    let ctx = Arc::new(ReadContext {
        state_dir: root.path().to_owned(),
    });
    let mut shadow = MethodRegistry::broker(None, || 0);
    agents::register_shadow(&mut shadow, ctx.clone());
    let mut writable = MethodRegistry::broker(None, || 0);
    let feed = agents::register_with_feed(&mut writable, ctx);
    let before = fs::read(root.path().join(LOG)).unwrap();
    assert_eq!(
        feed.append_worker_notification(&json!({}), &json!({"code":"ignored"}))
            .unwrap(),
        Value::Null
    );
    assert_eq!(fs::read(root.path().join(LOG)).unwrap(), before);
}

#[tokio::test]
async fn ordinary_wait_observes_updates_without_polling_or_losing_the_first_edge() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    #[derive(Default)]
    struct Sessions {
        samples: AtomicUsize,
        ready: AtomicBool,
        sampled: tokio::sync::Notify,
    }
    impl Runtime for Sessions {
        fn wait_snapshot(&self, id: &str, _: u64, _: usize) -> Option<Value> {
            let ready = self.ready.load(SeqCst);
            self.samples.fetch_add(1, SeqCst);
            self.sampled.notify_one();
            Some(json!({"sessionId":id, "truth":{"terminal":false},
                "status":if ready {"needs-input"} else {"working"}}))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    state(dir.path());
    let sessions = Arc::new(Sessions::default());
    let feed = Arc::new(Feed::with_ports(
        dir.path(),
        Arc::new(Reuse),
        sessions.clone(),
    ));
    let request = json!({"actorSessionId":ACTOR, "targets":[{"sessionId":WORKER,
        "completionTarget":1}],"timeoutSeconds":5});
    let raw = RawValue::from_string(jsjson::stringify(&request).unwrap()).unwrap();
    let task = tokio::spawn(feed.clone().dispatch("agent.worker.wait", raw));
    timeout(Duration::from_secs(2), sessions.sampled.notified())
        .await
        .unwrap();
    feed.session_updated(ACTOR, &json!({"state":"working"}))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(sessions.samples.load(SeqCst), 1);
    sessions.ready.store(true, SeqCst);
    feed.session_updated(
        WORKER,
        &json!({"state":"blocked-composer","completedTurns":0}),
    )
    .unwrap();
    let answer = timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(answer["wait"]["state"], "settled");
    assert_eq!(answer["results"][0]["status"], "needs-input");
    assert_eq!(sessions.samples.load(SeqCst), 2);
}

async fn call(socket: &mut BufReader<UnixStream>, method: &str, p: Value) -> Value {
    let request = json!({"type":"request","id":1,"method":method,"params":p});
    let bytes = jsjson::stringify(&request).unwrap() + "\n";
    socket.get_mut().write_all(bytes.as_bytes()).await.unwrap();
    let mut response = String::new();
    timeout(Duration::from_secs(8), socket.read_line(&mut response))
        .await
        .unwrap()
        .unwrap();
    let parsed = jsjson::document(&response).unwrap();
    assert_eq!(parsed["ok"], true, "{response}");
    parsed["result"].clone()
}

#[tokio::test]
async fn socket_notify_two_clients_share_the_committed_cursor() {
    let dir = tempfile::Builder::new()
        .prefix("cd-notify")
        .tempdir_in("/tmp")
        .unwrap();
    let path = dir.path().join("test.sock");
    let root = dir.path().join("seed");
    state(&root);
    let ctx = Arc::new(ReadContext {
        state_dir: root.clone(),
    });
    let mut registry = MethodRegistry::broker(None, || 0);
    let feed = agents::register_with_feed(&mut registry, ctx);
    let mut server = BrokerServer::bind(&path, registry).await.unwrap();
    let task = tokio::spawn(async move {
        assert_eq!(
            server.serve_until(std::future::pending()).await.unwrap(),
            ShutdownReason::Request
        );
        server.close().await.unwrap();
    });
    let mut a = BufReader::new(UnixStream::connect(&path).await.unwrap());
    let mut b = BufReader::new(UnixStream::connect(&path).await.unwrap());
    let config = json!({"actorSessionId":ACTOR,"policy":{"wake":"off"}});
    assert_eq!(
        call(&mut a, "agent.notifications.configure", config).await["policy"]["wake"],
        "off"
    );
    let read = json!({"actorSessionId":ACTOR,"acknowledgeThrough":3});
    assert_eq!(
        call(&mut b, "agent.notifications.read", read).await["pending"],
        0
    );
    let actor = json!({"actorSessionId":ACTOR});
    assert_eq!(
        call(&mut a, "agent.notifications.peek", actor).await,
        json!({})
    );
    assert_eq!(
        call(&mut b, "broker.shutdown", json!({})).await["shuttingDown"],
        true
    );
    drop((a, b));
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    feed.stop().unwrap();
    assert_eq!(Inbox::load(&root).unwrap().pending_count(CID), 0);
}

#[tokio::test]
async fn attention_persists_exact_lease_across_restart_and_detects_reacquisition() {
    let root = tempfile::tempdir().unwrap();
    state(root.path());
    let path = root
        .path()
        .join("orchestration/worker-coordination-v1.jsonl");
    let mut row = jsjson::parse(&fs::read_to_string(&path).unwrap()).unwrap();
    let fixture = jsjson::document(include_str!("oracles/p2-notify/expected.json")).unwrap();
    let params = jsjson::stringify(&fixture["steps"][5]["params"]).unwrap();
    let arm = || {
        Arc::new(Feed::open(root.path())).dispatch(
            "agent.attention.arm",
            RawValue::from_string(params.clone()).unwrap(),
        )
    };
    row["subjects"][0]["lease"]["version"] = json!(7);
    row["subjects"][0]["lease"]["expiresAt"] = json!("2099-01-01T00:00:00.000Z");
    let write = |v: &Value| fs::write(&path, jsjson::stringify(v).unwrap() + "\n").unwrap();
    write(&row);
    let first = arm().await.unwrap();
    assert_eq!(first["authorities"][0]["leaseVersion"], 7);
    let restarted = arm().await.unwrap();
    assert_eq!(restarted["epoch"], first["epoch"]);
    assert_eq!(restarted["authorities"], first["authorities"]);
    assert_eq!(restarted["gaps"], json!([]));
    row["subjects"][0]["lease"]["version"] = json!(8);
    write(&row);
    let lost = arm().await.unwrap();
    assert_eq!(lost["gaps"][0]["reason"], "supervision-lost");
}
