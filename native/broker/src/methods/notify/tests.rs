use super::*;
use crate::{
    paths::AppPaths,
    protocol::{ClientFrame, RequestFrame, ServerFrame},
    server::Connection,
};
use std::{fs, os::unix::fs::PermissionsExt, time::Duration};

const LOG: &str = "orchestration/orchestrator-notifications-v1.jsonl";
const ACTOR: &str = "00000000-0000-4000-8000-000000000003";
const WORKER: &str = "00000000-0000-4000-8000-000000000001";
const RESIDENT: &str = "10000000-0000-4000-8000-000000000001";
const CID: &str = "orchestrator:fleet";
const RESIDENT_LOG: &str = "orchestration/strigoi/records.jsonl";

fn source() -> Document {
    jsjson::document(include_str!(
        "../../../tests/oracles/p2-notify/expected.json"
    ))
    .unwrap()
}
fn fixes() -> Document {
    jsjson::document(include_str!("../../../tests/oracles/p2-notify/fixes.json")).unwrap()
}
fn write(root: &Path, path: &str, body: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}
fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, entry) in source()["seed"].as_object().unwrap() {
        if let Some(body) = entry["body"].as_str() {
            write(dir.path(), name, body);
            fs::set_permissions(
                dir.path().join(name),
                fs::Permissions::from_mode(num(&entry["mode"]) as u32),
            )
            .unwrap();
        }
    }
    dir
}
fn raw(value: &Value) -> Box<RawValue> {
    RawValue::from_string(jsjson::stringify(value).unwrap()).unwrap()
}
fn wait(actor: &str) -> Box<RawValue> {
    raw(&json!({"actorSessionId": actor, "timeoutSeconds": 1,
        "targets":[{"sessionId": WORKER, "completionTarget":1}]}))
}

#[tokio::test]
async fn timed_out_during_final_replay_cannot_publish_or_ack_after_drain() {
    let dir = fixture();
    let feed = Arc::new(Feed::open(dir.path()));
    let before = fs::read(dir.path().join(LOG)).unwrap();
    let (entered, replaying) = tokio::sync::oneshot::channel();
    let (resume, blocked) = std::sync::mpsc::channel();
    *feed.replay_hook.lock() = Some(Box::new(move || {
        entered.send(()).unwrap();
        blocked.recv_timeout(Duration::from_secs(10)).unwrap();
    }));
    let task = tokio::spawn(feed.clone().dispatch("agent.worker.wait", wait(ACTOR)));
    tokio::time::timeout(Duration::from_secs(4), replaying)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        task.await.unwrap().unwrap_err().code,
        "CONTROL_PLANE_TIMEOUT"
    );
    resume.send(()).unwrap();
    // The blocking task held this gate before entering replay.
    feed.serialized(|| Ok(())).unwrap();
    assert_eq!(fs::read(dir.path().join(LOG)).unwrap(), before);
    assert!(feed.tickets.lock().is_empty());
}

#[test]
fn published_subject_is_reused_only_for_the_selected_coordination_file() {
    let dir = fixture();
    let feed = Feed::open(dir.path());
    let writer = &feed.shared.coordination;
    writer.startup(&feed.shared).unwrap();
    let selections = || {
        feed.shared
            .publication
            .get()
            .unwrap()
            .selections
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let subject = feed.notification_subject(WORKER).unwrap();
    assert_eq!(selections(), 1);
    assert_eq!(subject["origin"]["taskId"], "a");
    assert_eq!(subject["lease"]["controller"]["controllerId"], CID);
    assert_eq!(subject["lease"].as_object().unwrap().len(), 1);
    assert_eq!(writer.notification_subject("unknown"), Some(Value::Null));

    let path = dir
        .path()
        .join("orchestration/worker-coordination-v1.jsonl");
    let replacement = path.with_extension("replacement");
    let body = fs::read_to_string(&path).unwrap();
    fs::write(
        &replacement,
        body.replace(r#""taskId":"a""#, r#""taskId":"b""#),
    )
    .unwrap();
    fs::rename(replacement, &path).unwrap();
    assert!(writer.notification_subject(WORKER).is_none());
    assert_eq!(
        feed.notification_subject(WORKER).unwrap()["origin"]["taskId"],
        "b"
    );
    assert_eq!(selections(), 2);
    assert_eq!(
        writer.notification_subject(WORKER).unwrap()["origin"]["taskId"],
        "b"
    );
}

#[test]
fn unchanged_inbox_is_retained_and_changed_log_is_replayed() {
    let dir = fixture();
    let feed = Feed::open(dir.path());
    let peek = || feed.execute("agent.notifications.peek", &json!({"actorSessionId":ACTOR}));
    peek().unwrap();
    *feed.replay_hook.lock() = Some(Box::new(|| panic!("unexpected replay")));
    feed.execute(
        "agent.notifications.configure",
        &json!({"actorSessionId": ACTOR, "policy":{"wake":"off"}}),
    )
    .unwrap();
    peek().unwrap();
    assert!(feed.replay_hook.lock().take().is_some());
    fs::write(dir.path().join(LOG), "{}\n").unwrap();
    assert_eq!(peek().unwrap_err().code, "STORE_CORRUPT");
}

#[tokio::test]
async fn writable_registry_freeze_drains_feed_and_blocks_mutations_while_enabled() {
    let dir = fixture();
    let root = dir.path();
    let resident =
        jsjson::document(include_str!("../../../tests/oracles/p2-strigoi/agent.json")).unwrap();
    write(
        root,
        RESIDENT_LOG,
        text(&resident["before"][RESIDENT_LOG]["body"]),
    );
    let catalog = "sessions/catalog.jsonl";
    write(
        root,
        catalog,
        &(fs::read_to_string(root.join(catalog)).unwrap()
            + text(&resident["before"][catalog]["body"])),
    );
    let registry = Arc::new(
        MethodRegistry::for_state_mode(
            &AppPaths {
                broker_socket_path: root.join("unused.sock"),
                app_state_directory: root.into(),
            },
            None,
            true,
        )
        .unwrap(),
    );
    let feed = registry.feed.as_ref().unwrap();
    let before = fs::read(root.join(LOG)).unwrap();
    let held = feed.mutation_permit(RESIDENT).unwrap().unwrap();
    let control = registry.clone();
    let freeze = tokio::spawn(async move {
        let request = ClientFrame::Request(RequestFrame {
            id: 1,
            method: "strigoi.suspend".into(),
            params: raw(&json!({"mutationId":"freeze-test"})),
        });
        control.dispatch(&Connection::new().0, request).await
    });
    let end = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Err(e) = feed.mutation_permit(RESIDENT) {
            assert_eq!(e.code, "STRIGOI_FROZEN");
            break;
        }
        assert!(!freeze.is_finished() && std::time::Instant::now() < end);
        tokio::task::yield_now().await;
    }
    let actor = json!({"actorSessionId":RESIDENT});
    assert_eq!(
        feed.clone()
            .dispatch("agent.notifications.peek", raw(&actor))
            .await
            .unwrap(),
        json!({})
    );
    let oracle = source();
    for index in [0, 3, 5, 14, 15, 29] {
        let step = &oracle["steps"][index];
        let mut p = step["params"].clone();
        p["actorSessionId"] = json!(RESIDENT);
        let err = feed
            .clone()
            .dispatch(text(&step["method"]), raw(&p))
            .await
            .unwrap_err();
        assert_eq!(err.code, "STRIGOI_FROZEN", "{step}");
    }
    for (method, params) in [
        (
            "agent.workflow.create",
            json!({"actorSessionId":RESIDENT,"name":"freeze","participantSessionIds":[WORKER]}),
        ),
        (
            "agent.lease.control",
            json!({"actorSessionId":RESIDENT,"action":"acquire","scope":"worker","workerId":WORKER,
            "reason":"Replay synthetic grant","mutationId":"parity-acquired"}),
        ),
        (
            "agent.orchestrator.create",
            json!({"actorSessionId":RESIDENT,"provider":"claude","cwd":"/work","reason":"review",
            "model":"opus","effort":"max","name":"peer","mutationId":"try-1","projectRoot":null,
            "approval":{"kind":"standing","quote":"yes","channel":"other","grantedAt":"2026-10-09T04:02:03+03:00"}}),
        ),
    ] {
        let request = ClientFrame::Request(RequestFrame {
            id: 2,
            method: method.into(),
            params: raw(&params),
        });
        let response = registry.dispatch(&Connection::new().0, request).await;
        assert!(
            matches!(&response, ServerFrame::Response {outcome:Err(e),..} if e.code=="STRIGOI_FROZEN"),
            "{method}: {response:?}"
        );
    }
    for (actor, sender) in [(RESIDENT, ACTOR), (ACTOR, RESIDENT)] {
        let error = feed
            .enqueue_instruction(&json!({"actorSessionId":actor,"senderSessionId":sender,
            "targetSessionId":WORKER,"message":"freeze"}))
            .unwrap_err();
        assert_eq!(error.code, "STRIGOI_FROZEN");
    }
    assert_eq!(fs::read(root.join(LOG)).unwrap(), before);
    assert_eq!(
        fs::read_to_string(root.join(RESIDENT_LOG)).unwrap(),
        resident["before"][RESIDENT_LOG]["body"]
    );
    assert!(!freeze.is_finished());
    drop(held);
    let response = freeze.await.unwrap();
    assert!(
        matches!(response, ServerFrame::Response { outcome: Ok(_), .. }),
        "{response:?}"
    );
}

#[test]
fn persisted_max_uuid_matches_zod_on_publish_get_and_list() {
    let root = tempfile::tempdir().unwrap();
    let expected = fixes();
    let lower = text(&expected["lower"]);
    let mut record = jsjson::parse(lower).unwrap();
    assert_eq!(
        records::publish(root.path(), CID, None, &record).unwrap(),
        Some(record.clone())
    );
    let dir = root.path().join("orchestration/attention-v1");
    let file = fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
    assert_eq!(fs::read_to_string(&file).unwrap(), lower);
    assert_eq!(
        records::get(root.path(), CID).unwrap(),
        Some(record.clone())
    );
    assert_eq!(
        records::list_records(root.path()).unwrap(),
        [record.clone()]
    );
    let prior = record.clone();
    for epoch in [
        "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
        "Ffffffff-ffff-ffff-ffff-ffffffffffff",
    ] {
        record["epoch"] = json!(epoch);
        assert!(records::publish(root.path(), CID, Some(&prior), &record).is_err());
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), lower);
    record["epoch"] = json!("FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF");
    fs::write(&file, jsjson::stringify(&record).unwrap()).unwrap();
    assert_eq!(
        records::get(root.path(), CID).unwrap_err().code(),
        "ATTENTION_CORRUPT"
    );
    assert_eq!(
        records::list_records(root.path()).unwrap_err().code(),
        "ATTENTION_CORRUPT"
    );
}

#[test]
fn terminal_filters_before_selecting_the_last_real_prompt() {
    for case in rows(&fixes()["previews"]) {
        assert_eq!(
            terminal::preview(text(&case["input"])),
            case["result"],
            "{case}"
        );
    }
}

#[test]
fn sealed_predecessor_cancellation_preserves_historical_wake_bytes() {
    struct Once(Mutex<Option<String>>);
    impl Stamps for Once {
        fn now(&self) -> String {
            self.0.lock().take().expect("only one timestamp")
        }
        fn id(&self) -> String {
            panic!("no id required")
        }
    }
    let dir = fixture();
    let root = dir.path();
    let oracle = fixes();
    let case = &oracle["succession"];
    write(root, RESIDENT_LOG, text(&case["state"]));
    write(
        root,
        &format!("threads/turn-ledgers/{RESIDENT}.json"),
        &jsjson::stringify(&case["ledger"]).unwrap(),
    );
    let path = format!(
        "orchestration/attention-v1/{}.json",
        hex::encode(Sha256::digest(CID))
    );
    write(root, &path, text(&case["before"]));
    let feed = Feed::with_ports(
        root,
        Arc::new(Once(Mutex::new(Some(text(&case["at"]).into())))),
        Arc::new(System),
    );
    feed.serialized(|| feed.reconcile(CID, None)).unwrap();
    assert_eq!(fs::read_to_string(root.join(path)).unwrap(), case["after"]);
}

#[test]
fn pending_recovery_folds_rendered_targets_only_once_even_across_flushes() {
    let dir = fixture();
    let root = dir.path();
    let path = "orchestration/instructions.jsonl";
    let mut row = jsjson::parse(
        fs::read_to_string(root.join(path))
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    let mut log = String::new();
    for n in 1..=64 {
        row["targetSessionId"] = json!(format!("50000000-0000-4000-8000-{n:012}"));
        row["id"] = json!(format!("60000000-0000-4000-8000-{n:012}"));
        log += &jsjson::stringify(&row).unwrap();
        log.push('\n');
    }
    write(root, path, &log);
    let feed = Feed::open(root);
    let before = InstructionStore::fold_count();
    feed.recover_pending_instructions().unwrap();
    feed.recover_pending_instructions().unwrap();
    assert_eq!(InstructionStore::fold_count() - before, 64);
    feed.instruction_state(
        &json!({"instructionId": row["id"], "sessionId":row["targetSessionId"],
        "state":"completed", "at":row["updatedAt"]}),
    )
    .unwrap();
    feed.recover_pending_instructions().unwrap();
    assert_eq!(InstructionStore::fold_count() - before, 65);
}

#[test]
fn wait_expiring_between_commits_leaves_the_target_pending() {
    struct Clock {
        ids: std::sync::atomic::AtomicUsize,
        deadline: std::time::Instant,
    }
    impl Stamps for Clock {
        fn now(&self) -> String {
            "2026-12-15T00:00:00.000Z".into()
        }
        fn id(&self) -> String {
            if self.ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
                // Stall acknowledgement preparation, after the delivery sync.
                std::thread::sleep(
                    self.deadline
                        .saturating_duration_since(std::time::Instant::now()),
                );
            }
            uuid::Uuid::new_v4().to_string()
        }
    }
    let dir = fixture();
    let mut store = Inbox::load(dir.path()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let clock = Clock {
        ids: Default::default(),
        deadline,
    };
    assert_eq!(
        store
            .consume(&clock, CID, &format!("settled:{WORKER}:terminal"), deadline)
            .unwrap_err()
            .code(),
        "CONTROL_PLANE_TIMEOUT"
    );
    let store = Inbox::load(dir.path()).unwrap();
    assert_eq!(store.boundary.lines, 4);
    let pending = store.list_pending(CID, 0, 3, None, None);
    assert_eq!(pending[2]["deliveredVia"], json!(["wait"]));
}

#[test]
fn announcement_fifo_evicts_the_oldest_without_refreshing_replays() {
    let mut seen = producer::Announced::default();
    for n in 0..4096 {
        assert!(seen.insert(&n.to_string()));
    }
    assert!(!seen.insert("0"));
    assert!(seen.insert("4096"));
    assert!(!seen.insert("1"));
    assert!(seen.insert("0"));
    assert!(seen.insert("1"));
}

mod routing;

mod stores;
