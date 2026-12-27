//! Exercise the real service, queue, volatile lease credentials and read
//! projection against the selected store, without bypassing admission.
use super::*;
use crate::store::coordination_write::sqlite::transition;
use proptest::prelude::*;

fn activate(dir: &TempDir) {
    store::files::ensure_private_directory(dir.path()).unwrap();
    transition(dir.path(), "activate").unwrap();
}

#[test]
fn full_service_oracle_matches_typescript_on_sqlite_and_shadow() {
    for mode in ["activate", "shadow"] {
        let (dir, service, fixture) = setup();
        let root = dir.path();
        store::files::ensure_private_directory(root).unwrap();
        transition(root, mode).unwrap();
        let owner = store::files::try_acquire_file_lock(&root.join("broker.lock.sqlite"))
            .unwrap()
            .unwrap();
        service
            .shared
            .coordination
            .startup(&service.shared)
            .unwrap();
        let data = cases();
        for (i, step) in array(&data["steps"]).iter().enumerate() {
            let reply = run_step(&service, &fixture, step)
                .unwrap_or_else(|e| panic!("{mode} step {i} {e:?}"));
            assert_eq!(
                jsjson::stringify(&reply).unwrap(),
                jsjson::stringify(&step["result"]).unwrap(),
                "{mode} step {i}"
            );
            assert_eq!(
                service.shared.generation(Cache::Replay),
                num(&step["lines"]),
                "{mode} step {i}"
            );
        }
        drop(service);
        drop(owner);
        transition(root, "verify").unwrap();
        transition(
            root,
            if mode == "activate" {
                "downgrade"
            } else {
                "off"
            },
        )
        .unwrap();
        assert_eq!(fs::read(root.join(LOG)).unwrap(), EXPECTED);
    }
}

#[test]
fn warmed_fleet_reader_waits_for_sql_publication_and_holds_on_failed_ack() {
    use crate::projection::sessions::Sessions;
    use std::{
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    const WAIT: Duration = Duration::from_secs(10);
    for fail in [false, true] {
        let (dir, service, _) = setup();
        activate(&dir);
        let _owner = store::files::try_acquire_file_lock(&dir.path().join("broker.lock.sqlite"))
            .unwrap()
            .unwrap();
        let service = Arc::new(service);
        let shared = &service.shared;
        shared.coordination.startup(shared).unwrap();
        let sessions = Arc::new(Sessions::from_shared(shared.clone()).unwrap());
        let activity = || sessions.activity(Some((WORKER, true, 0, 100)));
        assert_eq!(sessions.worker_coordination().unwrap(), json!([]));
        assert_eq!(activity().unwrap()["events"], json!([]));
        let generation = shared.generation(Cache::Replay);
        let publication = shared.publication.get().unwrap();
        let blocked = &publication.blocked_sql_readers;
        let baseline = blocked.load(Ordering::Acquire);

        // The COMMIT has returned but the new projection and grants must
        // remain invisible. Dropping release also unblocks a failed test.
        let (committed, paused) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        *publication.after_sql_commit.lock() = Some(Box::new(move || {
            if committed.send(()).is_err() || resume.recv_timeout(WAIT * 3).is_err() {
                return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
            }
            if fail {
                return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
            }
            Ok(())
        }));
        let (send_result, result) = mpsc::channel();
        let writer = service.clone();
        let writing = thread::spawn(move || {
            let _ = send_result.send(call(&writer, HANDOFF, &first_handoff()));
        });
        paused.recv_timeout(WAIT).unwrap();
        let (send_page, page) = mpsc::channel();
        let reader = sessions.clone();
        let reading = thread::spawn(move || {
            let _ = send_page.send(reader.worker_coordination());
        });

        // Observe the actual contended lock, not a scheduling delay. Release
        // the writer before any assertion, including a missed wait or early read.
        let deadline = Instant::now() + WAIT;
        while blocked.load(Ordering::Acquire) == baseline
            && !reading.is_finished()
            && Instant::now() < deadline
        {
            thread::yield_now();
        }
        let waited = blocked.load(Ordering::Acquire) > baseline;
        let early = page.try_recv();
        let during = shared.generation(Cache::Replay);
        release.send(()).unwrap();
        assert!(waited, "warmed reader bypassed the SQL publication fence");
        assert!(matches!(early, Err(mpsc::TryRecvError::Empty)));
        assert_eq!(during, generation);
        let transfer = result.recv_timeout(WAIT).unwrap();
        let page = page.recv_timeout(WAIT).unwrap();
        writing.join().unwrap();
        reading.join().unwrap();

        if fail {
            assert_eq!(transfer.unwrap_err().code, "EIO");
            assert!(page.is_err());
            assert!(sessions.worker_coordination().is_err());
            assert!(activity().is_err());
            assert_eq!(shared.generation(Cache::Replay), generation);
            assert!(service.local.lock().credentials.is_empty());
        } else {
            let transfer = transfer.unwrap();
            assert_eq!(transfer["committed"], true);
            assert_eq!(shared.generation(Cache::Replay), generation + 1);
            for view in [page.unwrap(), sessions.worker_coordination().unwrap()] {
                assert_eq!(array(&view).len(), 2);
                for id in [WORKER, MANUAL] {
                    assert!(array(&view).iter().any(|s| s["sessionId"] == id));
                }
            }
            assert!(array(&activity().unwrap()["events"]).iter().any(|e| {
                e["kind"] == "worker.handoff" && e["causationId"] == transfer["handoffId"]
            }));
        }
    }
}

#[test]
fn failed_ack_after_sql_commit_holds_queue_and_pages_until_restart() {
    let (dir, service, f) = setup();
    activate(&dir);
    let request = first_handoff();
    let poll = json!({"actorSessionId":PEER,"workerId":MANUAL});
    assert!(
        call(&service, EVENTS, &poll)
            .unwrap()
            .get("handoffs")
            .is_none()
    );
    let sessions =
        crate::projection::sessions::Sessions::from_shared(service.shared.clone()).unwrap();
    sessions.worker_coordination().unwrap();
    sessions.activity(None).unwrap();
    let hook = service.shared.publication.get().unwrap();
    *hook.after_sql_commit.lock() = Some(Box::new(|| {
        Err(std::io::Error::from_raw_os_error(libc::EIO).into())
    }));
    let enqueue = || {
        service.enqueue(
            HANDOFF,
            Arc::new(Document(params::parse(HANDOFF, &request).unwrap())),
        )
    };
    let first = enqueue();
    let second = enqueue();
    assert_eq!(service.resolve(first).unwrap_err().code, "EIO");
    assert!(service.resolve(second).is_err());
    assert!(call(&service, EVENTS, &poll).is_err());
    assert!(sessions.worker_coordination().is_err());
    assert!(sessions.activity(None).is_err());
    assert!(
        hook.evidence_ownership(&service.shared, &[WORKER.into()], PEER)
            .is_err()
    );
    drop(sessions);
    assert!(service.local.lock().credentials.is_empty());
    assert_eq!(service.shared.generation(Cache::Replay), 0);
    drop(service);

    let mut recovered = Service::startup(dir.path());
    recovered.hooks = Box::new(f);
    recovered
        .shared
        .coordination
        .startup(&recovered.shared)
        .unwrap();
    // Restart alone restores no credentials. Only an admitted exact
    // receipt replay may recover the original recipient's two grants.
    assert!(recovered.local.lock().credentials.is_empty());
    let mut conflict = request.clone();
    conflict["directive"] = "different".into();
    assert_eq!(
        call(&recovered, HANDOFF, &conflict).unwrap_err().code,
        "MUTATION_ID_COLLISION"
    );
    assert!(recovered.local.lock().credentials.is_empty());
    let result = call(&recovered, HANDOFF, &request).unwrap();
    assert_eq!(result["committed"], true);
    assert_eq!(call(&recovered, HANDOFF, &request).unwrap(), result);
    assert_eq!(
        call(&recovered, EVENTS, &poll).unwrap()["handoffs"][0]["handoffId"],
        result["handoffId"]
    );
    let local = recovered.local.lock();
    assert_eq!(local.credentials.len(), 2);
    for worker in [WORKER, MANUAL] {
        let cid = text(&result["recipientControllerId"]);
        assert_eq!(local.credentials[&(cid.into(), worker.into())].version, 2);
    }
    drop(local);
    let state = store::WorkerCoordinationStore::new(dir.path())
        .load()
        .unwrap();
    assert_eq!(state.handoffs.len(), 1);
    assert_eq!(state.receipts.len(), 1);
}

#[test]
fn offline_lease_helpers_require_exclusive_broker_ownership() {
    let (dir, _, _) = setup();
    activate(&dir);
    let root = dir.path();
    let _owner = store::files::try_acquire_file_lock(&root.join("broker.lock.sqlite"))
        .unwrap()
        .unwrap();
    for result in [
        run_startup_migration(root, &[]),
        run_startup_liveness(root, &[]),
        expire_leases(root, "hold", "test"),
    ] {
        assert_eq!(
            result.unwrap_err().message,
            "Broker owns this state directory"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 12, ..ProptestConfig::default() })]
    #[test]
    fn repeated_or_conflicting_reports_have_identical_receipts_and_order(
        operations in prop::collection::vec((0u8..10,any::<bool>()),4..26)
    ) {
        let (v1,a,_)=setup();
        let (sql,b,_)=setup();
        activate(&sql);
        for (i,modified) in operations {
            let request=json!({"eventId":format!("reported-{i}"),"workerId":WORKER,"kind":"PROGRESS","summary":if modified{"two"}else{"one"}});
            let response=|s:&Service| call(s,SUBMIT,&request).map_err(|err|(err.code,err.message));
            prop_assert_eq!(response(&a),response(&b));
            let query=json!({"actorSessionId":ACTOR,"workerId":WORKER});
            let page=|s:&Service|call(s,EVENTS,&query).map_err(|err|(err.code,err.message));
            prop_assert_eq!(page(&a),page(&b));
        }
        drop(b);
        transition(sql.path(),"downgrade").unwrap();
        prop_assert_eq!(fs::read(v1.path().join(LOG)).unwrap(),fs::read(sql.path().join(LOG)).unwrap());
    }
}
