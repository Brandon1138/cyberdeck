use super::*;

#[test]
fn empty_poll_does_not_follow_replacement_at_equal_revision() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let mut first = seed(a.path(), 1);
    let mut next = seed(b.path(), 1);
    assert_eq!(
        first.page_revision().map(|(_, g, s)| (g, s)),
        next.page_revision().map(|(_, g, s)| (g, s))
    );
    let raw =
        RawValue::from_string(jsjson::stringify(&json!({"sessionId":SESSION})).unwrap()).unwrap();
    let mut last = None;
    // Keep counters equal, reverse which directory has a matching event.
    drop(first);
    let p = a.path().join("activity.jsonl");
    fs::write(&p, fs::read_to_string(&p).unwrap().replace(SESSION, RUN)).unwrap();
    first = AgentActivityStore::open_writable(a.path()).unwrap();
    assert_eq!(
        first.page_revision().map(|(_, g, s)| (g, s)),
        next.page_revision().map(|(_, g, s)| (g, s))
    );
    let empty = poll_page(
        &mut first,
        &mut last,
        "activity.readSession",
        &raw,
        Access::Blocking,
    )
    .unwrap()
    .unwrap();
    assert_eq!(empty["events"], json!([]));
    assert!(
        poll_page(
            &mut next,
            &mut last,
            "activity.readSession",
            &raw,
            Access::Inline
        )
        .is_none()
    );
    let full = poll_page(
        &mut next,
        &mut last,
        "activity.readSession",
        &raw,
        Access::Blocking,
    )
    .unwrap()
    .unwrap();
    assert_eq!(full["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn contended_activity_yields_to_status_and_retains_pin_order() {
    let home = tempfile::tempdir().unwrap();
    let paths = paths(home.path());
    let mut reg = writable(&paths, Some(seed(&paths.activity_directory(), 1)));
    let shared = reg.reads(Arc::new(ReadContext {
        state_dir: paths.app_state_directory.clone(),
    }));
    let (locked, ready) = oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let writer = tokio::task::spawn_blocking(move || {
        let _guard = shared.coordination.activity.lock();
        locked.send(()).unwrap();
        gate.recv_timeout(Duration::from_secs(2)).is_ok()
    });
    ready.await.unwrap();
    let (conn, _rx) = Connection::new();
    let (other, _rx2) = Connection::new();
    let mut before = Box::pin(call(&reg, &conn, "activity.health", Value::Null));
    let mut pin = Box::pin(call(&reg, &conn, PIN, json!({"runId":RUN,"pinned":true})));
    let mut after = Box::pin(call(&reg, &conn, "activity.read", json!({"runId":RUN})));
    assert!(futures::poll!(&mut before).is_pending());
    assert!(futures::poll!(&mut pin).is_pending());
    assert!(futures::poll!(&mut after).is_pending());
    call(&reg, &other, "broker.status", json!({}))
        .await
        .unwrap();
    release.send(()).unwrap();
    assert!(writer.await.unwrap());
    assert_eq!(before.await.unwrap()["pinned"], 0);
    assert_eq!(pin.await.unwrap()["pinned"], true);
    assert_eq!(after.await.unwrap()["health"]["pinned"], 1);
}
