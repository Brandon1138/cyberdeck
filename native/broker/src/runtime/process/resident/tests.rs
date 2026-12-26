use super::*;
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
#[ignore = "private subprocess entrypoint for unit fixtures"]
async fn supervisor_child() {
    run().await.unwrap();
}

pub(crate) struct Cleanup(pub Manifest);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = self.0.probe(Action::Stop, None);
    }
}
fn until(mut f: impl FnMut() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for fixture"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_releases_supervisor_registration_before_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.join("broker.sock");
    let identity = Identity {
        session: Uuid::new_v4(),
        incarnation: 1,
        generation: 1,
    };
    let spec = ProviderLaunchSpec {
        executable: "/bin/sh".into(),
        args: vec!["-c".into(), "read line".into()],
        cwd: root.into(),
        ..Default::default()
    };
    let link = launch(root, &socket, identity, &spec, 65536).unwrap();
    let _fixture = Cleanup(Manifest::load(root, &socket).unwrap());
    let path = Manifest::path(root);
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(root.join(LOCK))
        .unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    // Sample at delivery, before the next registry could discover a stale fence.
    let (_, _subscription) = link.subscribe(Arc::new(move |event| {
        if let RuntimeEvent::Exit(exit) = event {
            let _ = send.send((exit.exit_code, path.try_exists(), lock.try_lock()));
        }
    }));
    link.write(Bytes::from_static(b"done\n")).unwrap();
    let (code, manifest, acquired) = receive.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(code, 0);
    assert!(!manifest.unwrap(), "manifest still present at exit");
    acquired.expect("supervisor lock still held at exit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_pty_replay_and_exclusive_interrupted_claim() {
    exercise(false);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paired_pty_replay_and_exclusive_interrupted_claim() {
    exercise(true);
}
fn exercise(paired: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let _guard = paired.then(|| paired::enable(root));
    let socket = root.join("broker.sock");
    let identity = Identity {
        session: Uuid::new_v4(),
        incarnation: 8,
        generation: 3,
    };
    let spec = ProviderLaunchSpec {
        executable: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            r#"
trap 'exit 0' TERM
printf 'ready %s\n' "$$"
IFS= read -r first
while [ ! -f continue ]; do /bin/sleep .02; done
printf 'during-outage %s\n' "$first"
while IFS= read -r second; do printf 'same %s %s %s\n' "$$" "$first" "$second"; done
"#
            .into(),
        ],
        cwd: root.into(),
        ..Default::default()
    };
    let link = launch(root, &socket, identity.clone(), &spec, 65536).unwrap();
    let fixture = Cleanup(Manifest::load(root, &socket).unwrap());
    let m = &fixture.0;
    assert_eq!(m.supervisor == std::process::id(), paired);
    assert_eq!(m.provider, link.pid());
    assert!(Manifest::load(root, &root.join("other.sock")).is_err());
    until(|| String::from_utf8_lossy(&link.snapshot()).contains("ready"));
    let req = Uuid::new_v4();
    assert!(m.attach(Action::Adopt, Some(req), 65536).is_err());
    assert!(launch(root, &socket, identity, &spec, 65536).is_err());
    assert_eq!(Manifest::load(root, &socket).unwrap().provider, m.provider);
    link.write(Bytes::from_static(b"alpha\n")).unwrap();
    link.release_resident(req).unwrap();
    assert!(link.write(Bytes::from_static(b"stale\n")).is_err());
    assert!(link.kill(None).is_err());
    assert!(link.resize(10, 10).is_err());
    assert!(matches!(
        m.probe(Action::Status, Some(req)),
        Ok(Phase::Detached)
    ));
    assert!(
        m.attach(Action::Adopt, Some(Uuid::new_v4()), 65536)
            .is_err()
    );
    for i in 0..6 {
        let mut bad = m.clone();
        match i {
            0 => bad.domain.ino += 1,
            1 => bad.identity.generation += 1,
            2 => bad.identity.incarnation += 1,
            3 => bad.identity.session = Uuid::new_v4(),
            4 => bad.token = Uuid::new_v4(),
            _ => bad.provider += 1,
        }
        assert!(bad.attach(Action::Adopt, Some(req), 65536).is_err());
    }
    fs::write(root.join("continue"), []).unwrap();
    let first = m.attach(Action::Adopt, Some(req), 65536).unwrap();
    until(|| String::from_utf8_lossy(&first.snapshot()).contains("during-outage alpha"));
    assert!(m.attach(Action::Adopt, Some(req), 65536).is_err());
    drop(first);
    until(|| matches!(m.probe(Action::Status, Some(req)), Ok(Phase::Detached)));
    let second = m.attach(Action::Adopt, Some(req), 65536).unwrap();
    assert!(String::from_utf8_lossy(&second.snapshot()).contains("during-outage alpha"));
    second.resize(90, 32).unwrap();
    second.write(Bytes::from_static(b"beta\n")).unwrap();
    until(|| {
        String::from_utf8_lossy(&second.snapshot())
            .contains(&format!("same {} alpha beta", m.provider))
    });
    let next = Uuid::new_v4();
    second.release_resident(next).unwrap();
    assert!(m.attach(Action::Adopt, Some(req), 65536).is_err());
    let third = m.attach(Action::Abort, Some(next), 65536).unwrap();
    assert!(matches!(
        m.probe(Action::Status, Some(next)),
        Ok(Phase::Aborted)
    ));
    third.kill(Some(Signal::SIGTERM)).unwrap();
    until(|| !Manifest::path(root).exists());
    assert!(m.probe(Action::Status, Some(next)).is_err());
}
