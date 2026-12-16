use super::*;
use crate::{
    paths::AppPaths,
    protocol::{ClientFrame, RequestFrame, ServerFrame},
    server::{Connection, MethodRegistry},
    store::{SessionStore, coordination_write::Writer},
};
use serde_json::value::RawValue;
use std::{sync::mpsc, time::Duration};

fn registry(root: &Path) -> (MethodRegistry, Arc<Shared>) {
    let paths = AppPaths {
        app_state_directory: root.to_owned(),
        broker_socket_path: root.join("unused.sock"),
    };
    let mut registry = MethodRegistry::for_state_mode(&paths, None, true).unwrap();
    let shared = registry.reads(Arc::new(ReadContext {
        state_dir: root.to_owned(),
    }));
    (registry, shared)
}

async fn call(registry: &MethodRegistry, method: &str, params: Value) -> Value {
    let (connection, _rx) = Connection::new();
    let request = ClientFrame::Request(RequestFrame {
        id: 1,
        method: method.into(),
        params: RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
    });
    let ServerFrame::Response { outcome, .. } = registry.dispatch(&connection, request).await
    else {
        panic!("missing response");
    };
    outcome.unwrap()
}

#[test]
fn invalidated_fold_waits_for_sync_and_rejects_an_uncertain_line() {
    for fail in [true, false] {
        let (dir, _, _, _) = seed();
        let (_registry, shared) = registry(dir.path());
        let count = || shared.events(|h| Ok(h.state.handoffs.len()));
        assert_eq!(count().unwrap(), 0);
        shared.invalidate(Cache::Replay);
        let before = shared.generation(Cache::Replay);
        let publication = shared.publication.get().unwrap();
        let (entered, pending) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let once = std::sync::Once::new();
        *publication.before_sync.lock() = Some(Box::new(move || {
            once.call_once(|| {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(10)).unwrap();
            });
            if fail {
                return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
            }
            Ok(())
        }));
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                Writer::default().locked(dir.path(), &shared, |log| log.append(row(JOURNAL, 1)))
            });
            pending.recv_timeout(Duration::from_secs(10)).unwrap();
            let bytes = fs::read(dir.path().join(JOURNAL)).unwrap();
            let (send, read) = mpsc::channel();
            let (ready, waiting) = mpsc::channel();
            scope.spawn(move || {
                ready.send(()).unwrap();
                send.send(count()).unwrap();
            });
            waiting.recv().unwrap();
            let early = read.recv_timeout(Duration::from_millis(100));
            release.send(()).unwrap();
            assert!(matches!(early, Err(mpsc::RecvTimeoutError::Timeout)));
            assert_eq!(bytes.last(), Some(&b'\n'));
            assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 2);
            let result = writer.join().unwrap();
            let fold = read.recv_timeout(Duration::from_secs(10)).unwrap();
            if fail {
                assert!(result.is_err());
                assert!(fold.is_err());
                assert_eq!(shared.generation(Cache::Replay), before);
                *publication.before_sync.lock() = None;
                assert_eq!(count().unwrap(), 1);
            } else {
                result.unwrap();
                assert_eq!(fold.unwrap(), 1);
            }
            assert_eq!(shared.generation(Cache::Replay), before + 1);
        });
    }
}

#[tokio::test]
async fn unpin_keeps_both_families_until_retirement_commits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fixture = jsjson::parse(include_str!(
        "../../../../tests/oracles/p2-fleet/unpin.json"
    ))
    .unwrap();
    fs::create_dir(root.join("sessions")).unwrap();
    fs::write(
        root.join(CATALOG),
        fixture["before"][1]["body"].as_str().unwrap(),
    )
    .unwrap();
    let (registry, shared) = registry(root);
    let agents = Agents::new(shared);
    let id = "10000000-0000-4000-8000-000000000001";
    let args = json!({"sessionId":id});
    assert_eq!(agents.retained_sessions().unwrap()[0]["pinned"], true);
    let unpinned = call(&registry, "session.togglePin", args.clone()).await;
    assert_eq!(unpinned["pinned"], false);
    assert_eq!(
        call(&registry, "session.list", json!({})).await,
        json!([unpinned])
    );
    assert_eq!(*agents.retained_sessions().unwrap()[0], unpinned);
    assert_eq!(
        call(&registry, "thread.read", args.clone()).await["events"],
        json!([])
    );
    let mut store = SessionStore::new(root);
    let rows = store.load().unwrap();
    let expired = Sessions::retention_candidates(&rows, &json!({}), now_ms()).unwrap();
    assert!(expired.contains(id));
    // The TS terminal sweep invokes the normal deletion path for each candidate.
    for session in expired {
        call(&registry, "session.delete", json!({"sessionId":session})).await;
    }
    assert!(store.load().unwrap().is_empty());
    assert_eq!(call(&registry, "session.list", json!({})).await, json!([]));
    assert!(agents.retained_sessions().unwrap().is_empty());
}

#[test]
fn ledger_io_error_is_not_an_empty_list_or_unknown_session() {
    use crate::methods::sessions::{Model, handle};
    let (dir, shared, sessions, _) = seed();
    let model = Model::new(Arc::new(sessions));
    fs::create_dir(dir.path().join("threads")).unwrap();
    let bad = dir.path().join("threads/turn-ledgers");
    fs::write(&bad, b"not a directory").unwrap();
    shared.invalidate(Cache::Catalog);
    for method in [
        "session.list",
        "thread.list",
        "session.launchRecord",
        "session.snapshot",
        "thread.read",
        "fleet.orchestratorOwnership",
        "telemetry.health",
    ] {
        let err = handle(&model, method, &json!({"sessionId":WORKER})).unwrap_err();
        assert_eq!(err.code, "ENOTDIR", "{method}: {err:?}");
    }
    fs::remove_file(bad).unwrap();
    assert_eq!(
        handle(&model, "session.list", &json!({})).unwrap()[0]["id"],
        WORKER
    );
}

#[tokio::test(flavor = "current_thread")]
async fn status_and_an_independent_request_finish_while_a_refresh_is_held() {
    let (dir, _, _, _) = seed();
    let (registry, shared) = registry(dir.path());
    let mut record = shared.catalog().unwrap().records[0].as_ref().clone();
    record["executionState"] = "active".into();
    record["exitCode"] = Value::Null;
    let (release, wait) = mpsc::channel();
    let (ready, entered) = tokio::sync::oneshot::channel();
    let owner = shared.clone();
    let blocker = std::thread::spawn(move || {
        let _hold = owner.transcript.lock();
        ready.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(10)).is_ok()
    });
    entered.await.unwrap();
    shared.committed_record(WORKER, Some(&record));
    let registry = Arc::new(registry);
    let reader = registry.clone();
    let refresh = tokio::spawn(async move { call(&reader, "session.list", json!({})).await });
    // The refresh pins membership before it waits for transcript hydration.
    tokio::time::timeout(Duration::from_secs(5), async {
        while shared.catalog.lock().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for i in 0..4 {
        record["name"] = format!("version {i}").into();
        shared.committed_record(WORKER, Some(&record));
    }
    assert!(!refresh.is_finished());
    let status = call(&registry, "broker.status", json!({})).await;
    assert_eq!(status["workers"]["activeWorkers"], 1);
    let other = call(&registry, "fleet.projects", json!({})).await;
    assert_eq!(other, json!([]));
    release.send(()).unwrap();
    assert!(blocker.join().unwrap());
    let pinned = refresh.await.unwrap();
    assert_eq!(pinned[0]["id"], WORKER);
    assert!(pinned[0].get("name").is_none());
    assert_eq!(
        call(&registry, "session.list", json!({})).await[0]["name"],
        "version 3"
    );
    shared.committed_record(WORKER, None);
    assert_eq!(
        call(&registry, "broker.status", json!({})).await["workers"]["activeWorkers"],
        0
    );
}

#[tokio::test]
async fn session_and_binding_lookups_release_superseded_records() {
    let (dir, _, _, _) = seed();
    let (registry, shared) = registry(dir.path());
    let requests = Sessions::from_shared(shared.clone()).unwrap();
    for n in 0..6 {
        let request = requests.record_arc(WORKER).unwrap().unwrap();
        let binding = requests.binding_record(WORKER).unwrap().unwrap();
        let old = Arc::downgrade(&request);
        assert!(Arc::ptr_eq(&request, &binding));
        let name = format!("name {n}");
        call(
            &registry,
            "session.rename",
            json!({"sessionId":WORKER,"name":name}),
        )
        .await;
        call(&registry, "thread.read", json!({"sessionId":WORKER})).await;
        assert_eq!(requests.record_arc(WORKER).unwrap().unwrap()["name"], name);
        drop(request);
        assert!(old.upgrade().is_some());
        drop(binding);
        assert!(old.upgrade().is_none());
    }
}

#[tokio::test]
async fn writable_notifications_follow_the_committed_feed_and_ack() {
    let (dir, _, _, _) = seed();
    let mut initial = row(JOURNAL, 1);
    initial["events"][0]["summary"] = "long summary ".repeat(35).into();
    append(dir.path(), JOURNAL, &initial);
    let (registry, shared) = registry(dir.path());
    let expected = &initial["events"][0];
    let mut events = Vec::new();
    shared
        .events(|history| {
            history.attention(
                expected["workerId"].as_str().unwrap(),
                0,
                u64::MAX,
                |e, _| events.push(e.clone()),
            )
        })
        .unwrap();
    let event = events
        .iter()
        .find(|e| e["eventId"] == expected["eventId"])
        .unwrap();
    for field in ["summary", "sequence", "taskId"] {
        assert_eq!(event[field], expected[field]);
    }
    registry.feed.as_ref().unwrap().recover().unwrap();
    let read = "agent.notifications.read";
    let args = json!({"actorSessionId":ACTOR});
    let inbox = call(&registry, read, args.clone()).await;
    assert_eq!(inbox["pending"], 1);
    let path = dir
        .path()
        .join("orchestration/orchestrator-notifications-v1.jsonl");
    let bytes = fs::read(&path).unwrap();
    assert!(!bytes.is_empty());
    call(
        &registry,
        "session.rename",
        json!({"sessionId":WORKER,"name":"later"}),
    )
    .await;
    let mut transfer = transaction();
    transfer["subjects"] = initial["subjects"].take();
    transfer["subjects"][0]["lease"]["controller"]["controllerId"] = "another".into();
    Writer::default()
        .locked(dir.path(), &shared, |log| log.append(transfer))
        .unwrap();
    assert_eq!(call(&registry, read, args.clone()).await, inbox);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let ack = json!({"actorSessionId":ACTOR, "acknowledgeThrough":inbox["nextCursor"]});
    assert_eq!(call(&registry, read, ack).await["pending"], 0);
    shared.invalidate(Cache::Replay);
    assert_eq!(call(&registry, read, args).await["pending"], 0);
}
