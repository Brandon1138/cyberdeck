use super::*;
use std::time::Duration;
use tokio::time::timeout;

fn shell(transport: Transport, script: &str) -> ProviderLaunchSpec {
    ProviderLaunchSpec {
        executable: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: "/".into(),
        transport,
        ..Default::default()
    }
}
async fn collect(p: &RuntimeHandle) -> (Vec<u8>, ProcessExit) {
    let (tx, mut rx) = mpsc::channel(64);
    let (prior, _guard) = p.subscribe(Arc::new(move |event| tx.try_send(event).unwrap()));
    let mut data = prior.to_vec();
    loop {
        match timeout(Duration::from_secs(8), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            RuntimeEvent::Output(chunk) => data.extend_from_slice(&chunk),
            RuntimeEvent::Exit(exit) => return (data, exit),
            RuntimeEvent::Failed(e) => panic!("{e}"),
        }
    }
}
#[tokio::test]
async fn pipe_drains_before_exit_and_replays_late() {
    let p = create_session_runtime(
        &shell(
            Transport::Pipe,
            r#"printf 'ok'; printf 'bad "quote"' >&2; exit 9"#,
        ),
        4096,
    )
    .await
    .unwrap();
    let (bytes, exit) = collect(&p).await;
    assert_eq!(
        exit,
        ProcessExit {
            exit_code: 9,
            signal: None
        }
    );
    let s = String::from_utf8(bytes.clone()).unwrap();
    assert!(
        s.contains("ok")
            && s.contains("{\"type\":\"cyberdeck_stderr\",\"text\":\"bad \\\"quote\\\"\"}\n"),
        "{s:?}"
    );
    assert_eq!(collect(&p).await, (bytes, exit));
    assert!(p.write(Bytes::new()).is_err());
    assert_eq!(p.recovery_process_group(), None);
    p.resize(80, 24).unwrap();
}
#[tokio::test]
async fn pty_controlling_tty_resize_and_io() {
    let spec = shell(
        Transport::Pty,
        r#"test -t 0 && test -t 1 && test -t 2 || exit 4; read line; printf 'got:%s:%s:' "$TERM" "$line"; /bin/stty size"#,
    );
    let p = create_session_runtime(&spec, 4096).await.unwrap();
    assert_eq!(p.recovery_process_group(), Some(p.pid()));
    p.resize(110, 31).unwrap();
    p.write(Bytes::from_static(b"hello\r")).unwrap();
    let (bytes, exit) = collect(&p).await;
    let output = String::from_utf8(bytes).unwrap();
    assert!(
        output.contains("got:xterm-256color:hello:31 110"),
        "{output:?}"
    );
    assert_eq!(exit.exit_code, 0);
    assert_eq!(p.snapshot(), output);
}
#[tokio::test]
async fn pty_kill_and_one_shot_exit() {
    let p = create_session_runtime(&shell(Transport::Pty, "exec /bin/cat"), 32)
        .await
        .unwrap();
    p.kill(Some(Signal::SIGKILL)).unwrap();
    assert_eq!(collect(&p).await.1.signal, Some(9));
    p.kill(None).unwrap();
}
#[test]
fn replay_retains_exact_bytes() {
    for size in [0, 1, 7, 16384, 16385, 131072] {
        let mut raw = PtyReplayBuffer::new(size);
        let mut oracle = vec![];
        for n in [2, 0, 500, 16433, 220000, 1, 200] {
            let chunk: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
            raw.append(&chunk);
            oracle.extend(chunk);
            assert_eq!(raw.snapshot(), &oracle[oracle.len().saturating_sub(size)..]);
        }
    }
}
#[test]
fn pty_decoder_preserves_partial_after_invalid() {
    use bytes::BytesMut;
    let mut carry = BytesMut::new();
    let decoded = pty::decode(BytesMut::from(&[0xff, b'x', 0xf0, 0x9f][..]), &mut carry);
    assert_eq!(decoded, "�x");
    assert_eq!(carry.as_ref(), &[0xf0, 0x9f]);
    let mut buf = carry.split();
    buf.extend_from_slice(&[0x91, 0x8b]);
    assert_eq!(pty::decode(buf, &mut carry), "👋");
    assert!(carry.is_empty());
}
