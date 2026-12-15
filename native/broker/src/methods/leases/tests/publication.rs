use super::*;
use std::sync::{Barrier, mpsc};
use std::time::Duration;

fn fail_sync() -> store::Result<()> {
    Err(std::io::Error::from_raw_os_error(nix::libc::EIO).into())
}

fn poll(service: &Service) -> MethodResult {
    call(
        service,
        EVENTS,
        &json!({"actorSessionId": PEER, "workerId": MANUAL}),
    )
}

#[test]
fn failed_sync_stays_uncertain_until_verified_retry_invalidates_warm_page() {
    let (dir, service, f) = setup();
    assert!(poll(&service).unwrap().get("handoffs").is_none());
    let publication = service.shared.publication.get().unwrap();
    *publication.before_sync.lock() = Some(Box::new(fail_sync));
    let attempt = || call(&service, HANDOFF, &first_handoff());
    assert_eq!(attempt().unwrap_err().code, "EIO");
    let path = dir.path().join(LOG);
    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
    assert_eq!(attempt().unwrap_err().code, "EIO");
    // A replacement writer for this registry cannot bypass the fence either.
    let mut second = Service::new(service.shared.clone());
    second.hooks = Box::new(f);
    assert_eq!(
        call(&second, HANDOFF, &first_handoff()).unwrap_err().code,
        "EIO"
    );
    assert!(second.local.lock().credentials.is_empty());
    assert!(service.local.lock().credentials.is_empty());
    assert!(poll(&service).is_err());
    assert_eq!(service.shared.generation(Cache::Replay), 0);
    assert_eq!(fs::read(&path).unwrap(), bytes);

    *publication.before_sync.lock() = None;
    let result = attempt().unwrap();
    assert_eq!(result["committed"], true);
    assert_eq!(service.local.lock().credentials.len(), 2);
    assert_eq!(service.shared.generation(Cache::Replay), 1);
    assert_eq!(
        poll(&service).unwrap()["handoffs"][0]["handoffId"],
        result["handoffId"]
    );
    assert_eq!(attempt().unwrap(), result);
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn recovery_refuses_replaced_inode_changed_line_or_extra_bytes() {
    for case in 0..3 {
        let (dir, service, _) = setup();
        let publication = service.shared.publication.get().unwrap();
        *publication.before_sync.lock() = Some(Box::new(fail_sync));
        let attempt = || call(&service, HANDOFF, &first_handoff());
        assert_eq!(attempt().unwrap_err().code, "EIO");
        *publication.before_sync.lock() = None;
        let path = dir.path().join(LOG);
        let original = fs::read_to_string(&path).unwrap();
        match case {
            0 => store::files::write_atomic_private_file(&path, &original).unwrap(),
            1 => {
                let edit = original.replacen("Finish", "Change", 1);
                assert_ne!(edit, original);
                assert_eq!(edit.len(), original.len());
                fs::write(&path, edit).unwrap();
            }
            _ => fs::write(&path, original + "\n").unwrap(),
        }
        let evidence = fs::read(&path).unwrap();
        assert_eq!(attempt().unwrap_err().code, "JOURNAL_CHANGED");
        assert!(poll(&service).is_err());
        assert_eq!(fs::read(path).unwrap(), evidence);
        assert!(service.local.lock().credentials.is_empty());
        assert_eq!(service.shared.generation(Cache::Replay), 0);
    }
}

#[test]
fn cold_poll_waits_for_complete_line_sync_and_cannot_publish_on_failure() {
    for fail in [true, false] {
        let (dir, service, _) = setup();
        let publication = service.shared.publication.get().unwrap();
        let written = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (a, b) = (written.clone(), release.clone());
        let attempts = AtomicU64::default();
        *publication.before_sync.lock() = Some(Box::new(move || {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                a.wait();
                b.wait();
            }
            if fail { fail_sync() } else { Ok(()) }
        }));
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| call(&service, HANDOFF, &first_handoff()));
            written.wait();
            let (send, recv) = mpsc::channel();
            let (ready, waiting) = mpsc::channel();
            let reader = &service;
            scope.spawn(move || {
                ready.send(()).unwrap();
                send.send(poll(reader)).unwrap();
            });
            waiting.recv().unwrap();
            let before = recv.recv_timeout(Duration::from_millis(100));
            let complete_line = fs::read(dir.path().join(LOG)).unwrap();
            release.wait();
            assert_eq!(complete_line.last(), Some(&b'\n'));
            assert!(matches!(before, Err(mpsc::RecvTimeoutError::Timeout)));
            let transfer = writer.join().unwrap();
            let page = recv.recv_timeout(Duration::from_secs(10)).unwrap();
            if fail {
                assert_eq!(transfer.unwrap_err().code, "EIO");
                assert!(page.is_err());
                assert_eq!(service.shared.generation(Cache::Replay), 0);
                assert!(service.local.lock().credentials.is_empty());
                *publication.before_sync.lock() = None;
                let id = jsjson::parse_slice(&complete_line).unwrap()["handoffs"][0]["handoffId"]
                    .clone();
                assert_eq!(poll(&service).unwrap()["handoffs"][0]["handoffId"], id);
                assert_eq!(service.shared.generation(Cache::Replay), 1);
                assert!(service.local.lock().credentials.is_empty());
            } else {
                assert_eq!(
                    page.unwrap()["handoffs"][0]["handoffId"],
                    transfer.unwrap()["handoffId"]
                );
            }
        });
    }
}
