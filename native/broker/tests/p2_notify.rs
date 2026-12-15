use cyberdeck_broker::{
    jsjson,
    methods::notify::{Feed, Runtime},
    store::{InstructionStore, OrchestratorNotificationStore, notifications::Stamps},
};
use parking_lot::Mutex;
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::VecDeque,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const EXPECTED: &str = include_str!("oracles/p2-notify/expected.json");
const LOG: &str = "orchestration/orchestrator-notifications-v1.jsonl";
const CID: &str = "orchestrator:fleet";
const ACTOR: &str = "00000000-0000-4000-8000-000000000003";
const WORKER: &str = "00000000-0000-4000-8000-000000000001";
const STAMP: &str = "2026-12-15T00:00:00.000Z";

#[derive(Default)]
struct Ports {
    ids: Mutex<VecDeque<String>>,
    working: AtomicBool,
}
impl Stamps for Ports {
    fn now(&self) -> String {
        STAMP.into()
    }
    fn id(&self) -> String {
        self.ids
            .lock()
            .pop_front()
            .expect("unexpected id allocation")
    }
}
impl Runtime for Ports {
    fn submit(&self, r: &Value, _source: &str) -> Option<cyberdeck_broker::protocol::MethodResult> {
        (r["message"] == "uncertain").then(|| {
            Err(cyberdeck_broker::protocol::RpcError::new(
                "INTERNAL_ERROR",
                "synthetic submission failure",
            ))
        })
    }
    fn wait_snapshot(&self, id: &str, _turn: u64, _limit: usize) -> Option<Value> {
        self.working.load(Ordering::Relaxed).then(||json!({"sessionId":id,"name":"worker","provider":"cursor",
            "completedTurns":0,"text":"No useful provider output yet","truth":{"completedTurns":0,"canonicalTurns":0,
            "pendingInstructions":0,"composerOccupied":false,"modalOpen":false,"taskOutcome":"unknown","state":"working",
            "terminal":false,"detail":"Provider turn in flight"},"status":"working"}))
    }
}
fn seed(root: &Path, entries: &Value) {
    for (name, file) in entries.as_object().unwrap() {
        let path = root.join(name);
        if let Some(body) = file["body"].as_str() {
            fs::write(&path, jsjson::node_utf8(body).as_bytes()).unwrap();
        } else {
            fs::create_dir_all(&path).unwrap();
        }
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(file["mode"].as_u64().unwrap() as u32),
        )
        .unwrap();
    }
}
fn snapshot(root: &Path) -> Value {
    fn visit(root: &Path, dir: &Path, result: &mut Value) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let key = path.strip_prefix(root).unwrap().to_str().unwrap();
            let metadata = path.symlink_metadata().unwrap();
            result[key] = json!({"mode":metadata.permissions().mode() & 0o7777});
            if metadata.is_dir() {
                visit(root, &path, result);
            } else {
                assert!(metadata.is_file());
                result[key]["body"] = json!(jsjson::from_utf16(
                    fs::read_to_string(&path).unwrap().encode_utf16()
                ));
            }
        }
    }
    let mut result = json!({});
    visit(root, root, &mut result);
    result
}
fn raw(v: &Value) -> Box<RawValue> {
    RawValue::from_string(jsjson::stringify(v).unwrap()).unwrap()
}
#[tokio::test]
async fn real_ts_oracle_every_rpc_and_commit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let expected = jsjson::document(EXPECTED).unwrap();
    let mut tree = expected["seed"].clone();
    seed(root, &tree);
    let ports = Arc::new(Ports::default());
    let feed = Arc::new(Feed::with_ports(root, ports.clone(), ports.clone()));
    for (i, step) in expected["steps"].as_array().unwrap().iter().enumerate() {
        let method = step["method"].as_str().unwrap();
        let label = format!("step {} {method}", i + 1);
        let p = &step["params"];
        ports
            .working
            .store(step["working"] == true, Ordering::Relaxed);
        ports.ids.lock().extend(
            step["ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned()),
        );
        let start = Instant::now();
        let reply = match method {
            "launch.prepare" => feed.prepare_launch(
                ACTOR,
                &json!({"id":WORKER,"cwd":"/work"}),
                "first",
                "00000000-0000-4000-8000-000000000080",
                true,
            ),
            "launch.recover" => feed.recover_launch_instructions().map(|_| Value::Null),
            "agent.thread.enqueue" => feed.enqueue_instruction(p),
            "session.update" => feed.session_updated(WORKER, p).map(|_| Value::Null),
            "budget" => feed
                .append_budget_notification(WORKER, p)
                .map(|_| Value::Null),
            "schedule" => feed.schedule(CID).map(|_| Value::Null),
            "enqueue.broker" => feed.enqueue_broker(p),
            "flush" => feed.flush_instructions(WORKER).map(Value::Array),
            "instruction.state" => feed.instruction_state(p).map(|_| Value::Null),
            "worker.event" => feed
                .append_worker_notification(p, &json!({"code":"accepted"}))
                .map(|_| Value::Null),
            "handoff" => feed.append_handoff_notifications(p).map(|_| Value::Null),
            _ => feed.clone().dispatch(method, raw(p)).await,
        };
        if step["response"]["wait"]["state"] == "timed-out" {
            assert!(start.elapsed() >= Duration::from_millis(980));
        }
        let result = if step["invalid"] == true {
            let error = reply.unwrap_err();
            json!({"code":error.code,"message":error.message})
        } else {
            reply.unwrap_or_else(|e| panic!("{label}: {e:?}"))
        };
        assert_eq!(
            jsjson::stringify(&result).unwrap(),
            jsjson::stringify(&step["response"]).unwrap(),
            "{label}"
        );
        assert!(ports.ids.lock().is_empty(), "{label}");
        for (path, file) in step["changes"].as_object().unwrap() {
            if let Some(suffix) = file["append"].as_str() {
                let body = tree[path]["body"].as_str().unwrap().to_owned();
                tree[path]["body"] = json!(body + suffix);
            } else if file.is_null() {
                tree.as_object_mut().unwrap().shift_remove(path);
            } else {
                tree[path] = file.clone();
            }
        }
        let actual = snapshot(root);
        for (path, file) in tree.as_object().unwrap() {
            assert_eq!(&actual[path], file, "{label}: {path}");
        }
        assert_eq!(
            actual.as_object().unwrap().len(),
            tree.as_object().unwrap().len(),
            "{label}: extra files"
        );
    }
    assert_eq!(
        OrchestratorNotificationStore::load(root)
            .unwrap()
            .pending_count(CID),
        0
    );
    assert_eq!(
        InstructionStore::new(root).list(Some(WORKER)).unwrap()[0]["status"],
        "acknowledged"
    );
    assert!(root.join(LOG).exists());
    assert!(
        !root
            .join(format!("orchestrators/{ACTOR}/notice.json"))
            .exists()
    );
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), &jsjson::document(EXPECTED).unwrap()["seed"]);
    dir
}

fn risk(id: &str) -> Value {
    json!({"workerId":WORKER,"eventId":id,"kind":"RISK","summary":"risk","severity":"warning"})
}

#[test]
fn capacity_drops_oldest_progress_and_keeps_dedupe_history() {
    let dir = fixture();
    let path = dir.path().join(LOG);
    let initial = fs::read_to_string(&path).unwrap();
    let mut template = jsjson::document(initial.lines().next().unwrap()).unwrap();
    let mut log = String::new();
    let id = |n: i32| format!("00000000-0000-4000-8000-{n:012}");
    for cursor in 1..=200 {
        template["recordId"] = json!(id(1000 + cursor));
        let item = &mut template["notification"];
        item["id"] = json!(id(2000 + cursor));
        item["cursor"] = json!(cursor);
        item["kind"] = json!(if matches!(cursor, 5 | 12) {
            "progress"
        } else {
            "risk"
        });
        item["dedupeKey"] = json!(format!("event:e{cursor}"));
        log.push_str(&jsjson::stringify(&template).unwrap());
        log.push('\n');
    }
    use sha2::{Digest, Sha256};
    let expected = jsjson::document(EXPECTED).unwrap();
    let capacity = &expected["capacity"];
    assert_eq!(
        hex::encode(Sha256::digest(log.as_bytes())),
        capacity["seedSha256"]
    );
    fs::write(&path, &log).unwrap();
    let ports = Arc::new(Ports::default());
    ports.ids.lock().extend(
        capacity["ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned()),
    );
    let ack = json!({"code":"accepted"});
    let out = Feed::with_ports(dir.path(), ports.clone(), ports)
        .append_worker_notification(&risk("new"), &ack)
        .unwrap();
    assert_eq!(out["dropped"], 1);
    assert_eq!(
        fs::read_to_string(&path).unwrap()[log.len()..],
        *capacity["suffix"].as_str().unwrap()
    );
    let inbox = OrchestratorNotificationStore::load(dir.path()).unwrap();
    assert_eq!(inbox.head_cursor(CID), 201);
    assert_eq!(inbox.pending_count(CID), 200);
    assert_eq!(inbox.dropped(CID)["sinceAcknowledged"], 1);
    let pending = inbox.list_pending(CID, 0, 50, Some(&["progress"]), None);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["cursor"], 12);
    let bytes = fs::read(&path).unwrap();
    let repeat = Feed::open(dir.path())
        .append_worker_notification(&risk("e5"), &ack)
        .unwrap();
    assert_eq!(repeat["outcome"], "duplicate");
    assert!(repeat.get("record").is_none());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn canonical_gate_serializes_writers_across_aliases() {
    let root = fixture();
    let alias = tempfile::tempdir().unwrap();
    let link = alias.path().join("link");
    std::os::unix::fs::symlink(root.path(), &link).unwrap();
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|s| {
        for (i, path) in [root.path(), link.as_path(), root.path(), link.as_path()]
            .into_iter()
            .enumerate()
        {
            let start = &barrier;
            s.spawn(move || {
                let feed = Feed::open(path);
                start.wait();
                for j in 0..4 {
                    feed.append_worker_notification(
                        &risk(&format!("thread-{i}-{j}")),
                        &json!({"code":"accepted"}),
                    )
                    .unwrap();
                }
            });
        }
    });
    let inbox = OrchestratorNotificationStore::load(root.path()).unwrap();
    assert_eq!(inbox.head_cursor(CID), 19);
    assert_eq!(inbox.pending_count(CID), 19);
    assert_eq!(inbox.boundary.tail_bytes, 0);
}

#[tokio::test]
async fn acknowledged_receipt_survives_interrupted_log_commit() {
    let root = fixture();
    let expected = jsjson::document(EXPECTED).unwrap();
    let feed = Arc::new(Feed::open(root.path()));
    let arm = &expected["steps"][5]["params"];
    let result = feed
        .clone()
        .dispatch("agent.attention.arm", raw(arm))
        .await
        .unwrap();
    let mut read = expected["steps"][10]["params"].clone();
    read["attentionEpoch"] = result["epoch"].clone();
    let page = feed
        .clone()
        .dispatch("agent.notifications.read", raw(&read))
        .await
        .unwrap();
    read["attentionReceiptId"] = page["attention"]["receiptId"].clone();
    let path = root.path().join(LOG);
    let before = fs::read(&path).unwrap();
    let ack = feed
        .dispatch("agent.notifications.read", raw(&read))
        .await
        .unwrap();
    assert_eq!(ack["pending"], 2);
    // Keep the committed attention file, lose only the second journal append.
    fs::write(&path, before).unwrap();
    let retry = Arc::new(Feed::open(root.path()))
        .dispatch("agent.notifications.read", raw(&read))
        .await
        .unwrap();
    assert_eq!(retry["pending"], 2);
    let inbox = OrchestratorNotificationStore::load(root.path()).unwrap();
    let page = inbox.list_pending(CID, 0, 50, None, None);
    assert_eq!(page[0]["cursor"], 1);
    assert_eq!(page[1]["cursor"], 3);
    let record = fs::read_dir(root.path().join("orchestration/attention-v1"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let wrong = record.with_file_name(format!("{}.json", "0".repeat(64)));
    fs::rename(record, wrong).unwrap();
    assert_eq!(
        Feed::open(root.path()).recover().unwrap_err().code,
        "ATTENTION_CORRUPT"
    );
}

#[tokio::test]
async fn settlement_catch_up_dedupes_restarts_and_wait_consumes_only_this_target() {
    let root = fixture();
    fs::create_dir(root.path().join("threads")).unwrap();
    let turn = json!({"id":ACTOR,"cursor":1,"sessionId":WORKER,"occurredAt":STAMP,"kind":"turn",
        "source":"provider","text":"done","data":{"turnNumber":1,"semanticTurnId":"cursor:one","transport":"terminal-replay-fallback"}});
    fs::write(
        root.path().join("threads/semantic-transcript.jsonl"),
        jsjson::stringify(&turn).unwrap() + "\n",
    )
    .unwrap();
    let log = root.path().join(LOG);
    Feed::open(root.path()).recover().unwrap();
    let bytes = fs::read(&log).unwrap();
    let feed = Arc::new(Feed::open(root.path()));
    feed.recover().unwrap();
    assert_eq!(fs::read(&log).unwrap(), bytes);
    let result = feed
        .clone()
        .dispatch(
            "agent.notifications.read",
            raw(&json!({"actorSessionId":ACTOR})),
        )
        .await
        .unwrap();
    let done = &result["notifications"][3]["result"];
    assert_eq!(done["text"], "done", "{result}");
    assert_eq!(done["retrieval"], "notification");
    let wait = feed
        .dispatch(
            "agent.worker.wait",
            raw(&json!({"actorSessionId":ACTOR,
        "targets":[{"sessionId":WORKER,"completionTarget":1}],"timeoutSeconds":1})),
        )
        .await
        .unwrap();
    assert_eq!(wait["results"][0]["retrieval"], "replay");
    let inbox = OrchestratorNotificationStore::load(root.path()).unwrap();
    assert_eq!(inbox.pending_count(CID), 2);
    assert_eq!(
        inbox.list_pending(CID, 0, 50, None, None)[1]["kind"],
        "intervention"
    );
}

#[tokio::test]
async fn writable_start_schedules_an_epoch_and_stop_fences_later_updates() {
    let dir = fixture();
    let feed = Arc::new(Feed::open(dir.path()));
    let actor = json!({"actorSessionId":ACTOR,"policy":{"coalesceMs":1,"wake":"off"}});
    feed.clone()
        .dispatch("agent.notifications.configure", raw(&actor))
        .await
        .unwrap();
    feed.start(tokio::runtime::Handle::current()).unwrap();
    let mut arm = jsjson::document(EXPECTED).unwrap()["steps"][5]["params"].clone();
    arm["reviewAt"] = json!("2099-12-15T00:00:00.000Z");
    let row = feed
        .clone()
        .dispatch("agent.attention.arm", raw(&arm))
        .await
        .unwrap();
    let file = fs::read_dir(dir.path().join("orchestration/attention-v1"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let read = || jsjson::document(&fs::read_to_string(&file).unwrap()).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if read().get("decision").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(read()["decision"]["reason"], "explicit-intervention");
    feed.stop().unwrap();
    arm["previousEpoch"] = row["epoch"].clone();
    arm["mutationId"] = json!(uuid::Uuid::new_v4());
    feed.dispatch("agent.attention.arm", raw(&arm))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(read().get("decision").is_none());
}

#[tokio::test]
async fn hook_seen_cursor_and_corrupt_sidecar() {
    let dir = fixture();
    let path = dir
        .path()
        .join(format!("orchestrators/{ACTOR}/notice-shown.json"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let shown = json!({"schemaVersion":1,"cursor":3,"via":"codex","shownAt":STAMP});
    fs::write(&path, jsjson::stringify(&shown).unwrap()).unwrap();
    let feed = Arc::new(Feed::open(dir.path()));
    let notice = || {
        feed.clone().dispatch(
            "agent.notifications.notice",
            raw(&json!({"actorSessionId":ACTOR})),
        )
    };
    assert_eq!(notice().await.unwrap(), json!({}));
    fs::write(path, "{").unwrap();
    assert_eq!(notice().await.unwrap()["notice"]["pending"], 3);
    assert_eq!(notice().await.unwrap(), json!({}));
}

#[tokio::test]
async fn delivery_that_outlives_the_caller_cannot_consume() {
    struct Late;
    impl Runtime for Late {
        fn wait_snapshot(&self, id: &str, _turn: u64, _limit: usize) -> Option<Value> {
            std::thread::sleep(Duration::from_millis(1400));
            Some(json!({"sessionId":id,"status":"exited","truth":{"terminal":true}}))
        }
    }
    let dir = fixture();
    let path = dir.path().join(LOG);
    let initial = fs::read(&path).unwrap();
    let ports = Arc::new(Ports::default());
    ports.ids.lock().push_back(ACTOR.to_owned());
    let feed = Arc::new(Feed::with_ports(dir.path(), ports, Arc::new(Late)));
    let p = json!({"actorSessionId":ACTOR,"targets":[{"sessionId":WORKER,"completionTarget":1}],"timeoutSeconds":1});
    let err = feed
        .dispatch("agent.worker.wait", raw(&p))
        .await
        .unwrap_err();
    assert_eq!(err.code, "CONTROL_PLANE_TIMEOUT");
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(fs::read(path).unwrap(), initial);
}
