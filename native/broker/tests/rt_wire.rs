//! Host-only smoke test. Never resolve a per-user socket or use ambient state.
use cyberdeck_broker::jsjson;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::net::UnixStream,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

struct PrivateBroker(Child);
impl Drop for PrivateBroker {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|s| s.is_none()) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn socket_rt_wire_writable_binary() {
    let home = tempfile::Builder::new()
        .prefix("cd-wire-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = home.path().join("b.sock");
    assert!(socket.is_absolute());
    let mut child = PrivateBroker(
        Command::new(env!("CARGO_BIN_EXE_cyberdeck-broker"))
            .env_clear()
            .env("HOME", home.path())
            .env("CYBERDECK_BROKER_SOCKET", &socket)
            .arg("--state-dir")
            .arg(home.path().join("state"))
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let limit = Duration::from_secs(10);
    let deadline = Instant::now() + limit;
    let stream = loop {
        match UnixStream::connect(&socket) {
            Ok(stream) => break stream,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "private broker exited before listen"
                );
                assert!(
                    Instant::now() < deadline,
                    "private broker did not listen: {e}"
                );
                sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("connect: {e}"),
        }
    };
    stream.set_read_timeout(Some(limit)).unwrap();
    stream.set_write_timeout(Some(limit)).unwrap();
    let mut client = BufReader::new(stream);
    let mut rpc = |id: u64, method: &str| -> Value {
        let request = json!({"type":"request","id":id,"method":method,"params":{}});
        writeln!(client.get_mut(), "{}", jsjson::stringify(&request).unwrap()).unwrap();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        let mut response = jsjson::parse(&line).unwrap();
        assert_eq!(response["type"], "response");
        assert_eq!(response["id"], id);
        assert_eq!(response["ok"], true, "{method} {response}");
        response["result"].take()
    };
    let status = rpc(1, "broker.status");
    assert_eq!(status["healthy"], true);
    assert_eq!(status["pid"], child.0.id());
    assert_eq!(rpc(2, "session.list"), json!([]));
    assert_eq!(rpc(3, "job.list"), json!([]));
    assert_eq!(rpc(4, "broker.shutdown"), json!({"shuttingDown":true}));
    drop(client);
    let deadline = Instant::now() + limit;
    loop {
        if let Some(exit) = child.0.try_wait().unwrap() {
            assert!(exit.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "private broker shutdown timed out"
        );
        sleep(Duration::from_millis(10));
    }
    assert!(!socket.exists());
}
