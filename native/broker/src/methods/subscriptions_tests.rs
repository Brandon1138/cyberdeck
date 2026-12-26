use super::*;
use std::io::Write;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_bus_coalesces_output_and_unsubscribe_cancels_pending_pushes() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = registry(tmp.path(), true);
    let (fleet, mut f) = Connection::new();
    let (local, mut l) = Connection::new();
    let expected = &golden()["io"];
    let version = json!({"schemaVersion":1});
    for _ in 0..2 {
        assert_eq!(
            wire(dispatch(&reg, &fleet, "fleet.subscribe", &Value::Null).await),
            expected["fleetAck"]
        );
        let ack = dispatch(&reg, &local, "local.worker.v1.subscribe", &version).await;
        assert_eq!(normalized_frame(ack, tmp.path()), expected["localAck"]);
    }
    assert!(f.try_recv().is_err() && l.try_recv().is_err());
    let live = reg.runtime().unwrap();
    // A single scheduled flush advances the local cursor once. Fleet waits
    // a further 100 ms and never receives a snapshot as an invalidation.
    for _ in 0..100 {
        live.bus.schedule(ID)
    }
    assert_eq!(
        normalized_frame(receive(&mut l).await, tmp.path()),
        expected["telemetry"]
    );
    assert_eq!(wire(receive(&mut f).await), expected["invalidation"]);
    call(&reg, &local, "local.worker.v1.unsubscribe", &version).await;
    call(&reg, &local, "local.worker.v1.subscribe", &version).await;
    for _ in 0..4 {
        live.update(ID)
    }
    for frame in expected["burst"].as_array().unwrap() {
        assert_eq!(normalized_frame(receive(&mut l).await, tmp.path()), *frame);
    }
    assert_eq!(wire(receive(&mut f).await), expected["invalidation"]);
    live.update(ID);
    call(&reg, &local, "local.worker.v1.unsubscribe", &version).await;
    call(&reg, &fleet, "fleet.unsubscribe", &Value::Null).await;
    live.update(ID);
    sleep(Duration::from_millis(180)).await;
    assert!(f.try_recv().is_err() && l.try_recv().is_err());
    let row = call(&reg, &local, "local.worker.v1.subscribe", &version).await;
    assert_eq!(row["cursor"], 7);
    drop(l);
    reg.sessions().unwrap().shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_upgrade_refusal_and_overlapping_roles_match_typescript() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = registry(tmp.path(), true);
    let (main, mut m) = Connection::new();
    let (watch, mut w) = Connection::new();
    let id = start(tmp.path(), &reg, &main).await;
    let p = json!({"sessionId":id});
    call(&reg, &main, "session.attach", &p).await;
    call(&reg, &watch, "session.watch", &p).await;
    let refused = dispatch(&reg, &watch, "session.attach", &p).await;
    assert_eq!(wire(refused), golden()["io"]["busy"]);
    call(&reg, &main, "session.watch", &p).await;
    let live = reg.runtime().unwrap();
    live.write(&id, Some(&main.id.to_string()), Bytes::from_static(b"A\n"))
        .await
        .unwrap();
    for (index, rx) in [&mut m, &mut w].into_iter().enumerate() {
        for frame in golden()["overlapping"][index].as_array().unwrap() {
            assert_eq!(normalized_frame(receive(rx).await, tmp.path()), *frame);
        }
        assert!(rx.try_recv().is_err());
    }
    call(&reg, &watch, "session.detach", &p).await;
    call(&reg, &main, "session.detach", &p).await;
    let session = live.session(&id).unwrap();
    assert_eq!(session.lock().watcher_count(), 0);
    assert!(session.lock().controller().is_none());
    reg.sessions().unwrap().shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_session_start_and_output_invalidate_fleet_and_live_worker_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = registry(tmp.path(), true);
    let (fleet, mut f) = Connection::new();
    let (worker, mut w) = Connection::new();
    call(&reg, &fleet, "fleet.subscribe", &json!({})).await;
    let id = start(tmp.path(), &reg, &worker).await;
    assert_eq!(receive(&mut f).await, ServerFrame::FleetInvalidated);
    let local = call(
        &reg,
        &worker,
        "local.worker.v1.subscribe",
        &json!({"schemaVersion":1}),
    )
    .await;
    assert_eq!(local["workers"][0]["sessionId"], id);
    assert_eq!(local["workers"][0]["commands"]["stop"], true);
    let snapshot = call(&reg, &fleet, "fleet.snapshot", &json!({})).await;
    assert_eq!(
        snapshot["snapshot"]["threads"][0]["runtimePresence"],
        "present"
    );
    call(
        &reg,
        &worker,
        "session.send",
        &json!({"sessionId":id,"data":"QQ=="}),
    )
    .await;
    let ServerFrame::LocalWorkerTelemetry { snapshot } = receive(&mut w).await else {
        panic!()
    };
    assert_eq!(snapshot["workers"][0]["sessionId"], id);
    assert!(snapshot["cursor"].as_u64() > local["cursor"].as_u64());
    assert_eq!(receive(&mut f).await, ServerFrame::FleetInvalidated);
    drop(w);
    drop(f);
    reg.sessions().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn backed_up_fleet_skips_invalidation_but_terminal_burst_retries_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = registry(tmp.path(), true);
    let core = reg.sessions().unwrap();
    let (conn, mut rx) = Connection::new();
    call(&reg, &conn, "fleet.subscribe", &json!({})).await;
    let peers = Peers::default();
    let (peer, turn) = peers.enter(&conn, &core);
    let _admitted = turn.wait().await;
    let sink = peer.attach(ID, AttachmentMode::Watch, None);
    for n in 0..32u8 {
        sink(runtime::RuntimeEvent::Output(Bytes::from(vec![n])))
    }
    sink(runtime::RuntimeEvent::Exit(runtime::ProcessExit {
        exit_code: 7,
        signal: None,
    }));
    core.registry().update(ID);
    sleep(Duration::from_millis(180)).await;
    for n in 0..32u8 {
        assert_eq!(
            receive(&mut rx).await,
            ServerFrame::Output {
                session_id: ID.into(),
                data: STANDARD.encode([n])
            }
        );
    }
    assert_eq!(
        receive(&mut rx).await,
        ServerFrame::SessionEnded {
            session_id: ID.into(),
            exit_code: 7
        }
    );
    assert!(rx.try_recv().is_err());
    core.registry().update(ID);
    assert_eq!(receive(&mut rx).await, ServerFrame::FleetInvalidated);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_grant_root_policy_durability_and_replay_match_typescript() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let reg = registry(root, true);
    let (c, _rx) = Connection::new();
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .canonicalize()
        .unwrap();
    let path = repo.to_str().unwrap();
    let grant_path = "orchestration/modal-answer-grants.jsonl";
    let want = &golden()["modal"];
    let policy = modal::Grants::new(root);
    for (i, enabled) in [None, Some(true), Some(true), Some(false), Some(false)]
        .into_iter()
        .enumerate()
    {
        let mut p = json!({"root":path,"ignored":true});
        if let Some(enabled) = enabled {
            p["enabled"] = enabled.into();
        }
        let reply = dispatch(&reg, &c, "modal.answers", &p).await;
        assert_eq!(
            normalized_frame(reply, root).replace(path, "/project"),
            want["grants"][i]
        );
        if i <= 1 {
            for d in &want["decisions"].as_array().unwrap()[i * 5..i * 5 + 5] {
                let got = policy
                    .decide(text(&d["kind"]), d["answer"].as_str(), || Some(path.into()))
                    .unwrap();
                assert_eq!(
                    jsjson::stringify(&got).unwrap().replace(path, "/project"),
                    jsjson::stringify(&d["decision"]).unwrap()
                );
            }
        }
    }
    let entries = rows(root, grant_path)
        .into_iter()
        .map(|s| s.replace(path, "/project"))
        .collect::<Vec<_>>();
    assert_eq!(json!(entries), want["rows"]);
    modes(root, &[grant_path, "orchestration"]);
    let subdir = dispatch(
        &reg,
        &c,
        "modal.answers",
        &json!({"root":repo.join("native")}),
    )
    .await;
    assert!(wire(subdir).contains(&format!(
        "Modal answer grant root must be the exact Git repository root: {path}"
    )));
    let missing = dispatch(
        &reg,
        &c,
        "modal.answers",
        &json!({"root":root.join("missing")}),
    )
    .await;
    assert!(wire(missing).contains("ENOENT: no such file or directory"));
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(root.join(grant_path))
        .unwrap();
    file.write_all(b" \r\n{torn").unwrap();
    assert!(!policy.allows_root(path).unwrap());
    file.write_all(b"\n").unwrap();
    assert_eq!(
        policy.allows_root(path).unwrap_err().message,
        "Invalid modal answer grant at line 4"
    );
    assert_eq!(
        policy.evaluate(None, "plan-confirm", None).unwrap()["allowed"],
        false
    );
    reg.sessions().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_explicit_target_is_conditionally_cleared_once() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = registry(tmp.path(), true);
    let (c, _rx) = Connection::new();
    let identity = "😃".repeat(200);
    FleetDetachStore::new(tmp.path())
        .record(&identity, ID)
        .unwrap();
    let p = json!({"detachIdentity":identity});
    for status in ["stale", "none"] {
        assert_eq!(call(&reg, &c, "fleet.reattach", &p).await["status"], status);
    }
    assert_eq!(rows(tmp.path(), "ui/fleet-detaches.jsonl").len(), 2);
    reg.sessions().unwrap().shutdown().await.unwrap();
}

// Keep the registration result so the transport-facing (no response on
// success) interface can be exercised without binding a socket.
fn controls(root: &Path) -> (MethodRegistry, Arc<SessionIo>) {
    let mut reg = MethodRegistry::broker(None, || 0);
    let ctx = Arc::new(crate::projection::context::ReadContext {
        state_dir: root.to_owned(),
    });
    let sessions = Arc::new(Sessions::from_shared(reg.reads(ctx)).unwrap());
    sessions.enable_writes();
    crate::methods::sessions::core::register(
        &mut reg,
        sessions.clone(),
        crate::store::SessionStore::new(root),
        Vec::new(),
        None,
        root.join("unused.sock"),
    )
    .unwrap();
    let io = register(&mut reg, sessions);
    io.core.registry().register_adapter(Arc::new(Echo));
    (reg, io)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncorrelated_control_adapter_shares_ownership_and_never_records_a_bare_detach() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, io) = controls(tmp.path());
    let (c, mut rx) = Connection::new();
    let id = start(tmp.path(), &reg, &c).await;
    let p = json!({"sessionId":id,"detachIdentity":"explicit-only"});
    let input = || ClientFrame::Input {
        session_id: id.clone(),
        data: "QQ==".into(),
    };
    let resize = || ClientFrame::Resize {
        session_id: id.clone(),
        cols: 120,
        rows: 30,
    };
    let refused = || {
        Some(ServerFrame::ProtocolError(RpcError::invalid_frame(
            "Watch clients are read-only",
        )))
    };
    assert_eq!(io.control_frame(&c, input()).await, refused());
    call(&reg, &c, "session.watch", &p).await;
    assert_eq!(io.control_frame(&c, resize()).await, refused());
    call(&reg, &c, "session.attach", &p).await;
    assert_eq!(io.control_frame(&c, resize()).await, None);
    assert_eq!(io.control_frame(&c, input()).await, None);
    assert_eq!(
        receive(&mut rx).await,
        ServerFrame::Output {
            session_id: id.clone(),
            data: "QQ==".into()
        }
    );
    assert_eq!(
        io.control_frame(&c, ClientFrame::Detach { session_id: id })
            .await,
        None
    );
    assert!(!tmp.path().join("ui/fleet-detaches.jsonl").exists());
    io.core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_attachment_survives_abandoned_waiter_and_close_releases_all() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, io) = controls(tmp.path());
    let (c, rx) = Connection::new();
    let id = start(tmp.path(), &reg, &c).await;
    let session = io.core.registry().session(&id).unwrap();
    let (peer, reserved) = io.peers.enter(&c, &io.core);
    let turn = reserved.wait().await;
    let p = raw(&json!({"sessionId":id,"detachIdentity":"not-explicit"}));
    let mut pending = Box::pin(io.clone().request(c, "session.attach", p));
    assert!(futures::poll!(&mut pending).is_pending());
    drop(pending);
    drop(rx);
    drop(turn);
    wait(|| {
        let log = fs::read_to_string(tmp.path().join("events.jsonl")).unwrap_or_default();
        log.contains("session.detached")
    })
    .await;
    assert!(session.lock().controller().is_none());
    assert!(peer.mode(&id).is_none());
    assert!(!tmp.path().join("ui/fleet-detaches.jsonl").exists());
    io.core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_adjustment_schedules_enforcement_once_and_replay_survives_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let want = golden();
    let root = tmp.path();
    fs::create_dir(root.join("orchestration")).unwrap();
    fs::write(root.join(JOURNAL), text(&want["seed"])).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    for index in 0..2 {
        let (reg, io) = controls(root);
        let (conn, _events) = Connection::new();
        let observer = tx.clone();
        let path = root.join(JOURNAL);
        assert!(io.on_adjustment(move |id, budget| {
            assert_eq!(id, ID);
            assert!(fs::read_to_string(&path).unwrap().ends_with('\n'));
            observer.send(budget["revision"].as_u64().unwrap()).unwrap();
        }));
        let runtime = io.core.registry();
        runtime
            .insert(
                json!({"id":ID,"kind":"worker","executionState":"active"}),
                false,
            )
            .unwrap();
        let row = &want["commands"][index];
        assert_eq!(
            wire(dispatch(&reg, &conn, LOCAL, &row["params"]).await),
            row["frame"]
        );
        runtime.remove(ID);
        io.core.shutdown().await.unwrap();
    }
    assert_eq!(rx.try_iter().collect::<Vec<_>>(), [2]);
    assert_eq!(rows(root, JOURNAL).len(), 2);
}

// Host-only. Exercise the connection writer and EOF cleanup on disposable
// Unix streams. The provider remains the raw fixture, even on the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_live_attachment_echo_replay_and_disconnect() {
    use crate::server::{BrokerServer, ShutdownReason};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixStream,
    };
    async fn read(peer: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        timeout(Duration::from_secs(8), peer.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        jsjson::parse(&line).unwrap()
    }
    async fn send(peer: &mut BufReader<UnixStream>, method: &str, params: Value) {
        let request = json!({"type":"request","id":1,"method":method,"params":params});
        let mut bytes = jsjson::to_vec(&request).unwrap();
        bytes.push(b'\n');
        peer.get_mut().write_all(&bytes).await.unwrap();
    }
    let tmp = tempfile::Builder::new()
        .prefix("cd-io")
        .tempdir_in("/tmp")
        .unwrap();
    let path = tmp.path().join("test.sock");
    let reg = registry(tmp.path(), true);
    let core = reg.sessions().unwrap();
    let (owner, _rx) = Connection::new();
    let id = start(tmp.path(), &reg, &owner).await;
    let session = core.registry().session(&id).unwrap();
    let mut server = BrokerServer::bind(&path, reg).await.unwrap();
    let task = tokio::spawn(async move {
        assert_eq!(
            server.serve_until(std::future::pending()).await.unwrap(),
            ShutdownReason::Request
        );
        server.close().await.unwrap();
    });
    let mut a = BufReader::new(UnixStream::connect(&path).await.unwrap());
    let mut b = BufReader::new(UnixStream::connect(&path).await.unwrap());
    send(
        &mut a,
        "session.attach",
        json!({"sessionId":id,"detachIdentity":"owner"}),
    )
    .await;
    assert_eq!(
        read(&mut a).await["result"]["data"],
        STANDARD.encode(b"Fixture ready\r\n")
    );
    send(&mut b, "session.watch", json!({"sessionId":id})).await;
    assert_eq!(read(&mut b).await["ok"], true);
    send(
        &mut a,
        "session.send",
        json!({"sessionId":id,"data":"QQ=="}),
    )
    .await;
    let mut pair = [read(&mut a).await, read(&mut a).await];
    if pair[0]["type"] == "response" {
        pair.swap(0, 1)
    }
    assert_eq!(
        pair[0],
        json!({"type":"output","sessionId":id,"data":"QQ=="})
    );
    assert_eq!(pair[1]["result"]["sent"], true);
    assert_eq!(read(&mut b).await, pair[0]);
    drop(a);
    wait(|| session.lock().controller().is_none()).await;
    assert!(!tmp.path().join("ui/fleet-detaches.jsonl").exists());
    send(&mut b, "session.attach", json!({"sessionId":id})).await;
    assert_eq!(
        read(&mut b).await["result"]["data"],
        STANDARD.encode(b"Fixture ready\r\nA")
    );
    send(&mut b, "session.detach", json!({"sessionId":id})).await;
    assert_eq!(read(&mut b).await["result"]["detached"], true);
    send(&mut b, "broker.shutdown", json!({})).await;
    assert_eq!(read(&mut b).await["ok"], true);
    drop(b);
    timeout(Duration::from_secs(8), task)
        .await
        .unwrap()
        .unwrap();
    core.shutdown().await.unwrap();
    assert!(!path.exists());
}
