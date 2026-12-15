//! Host only, synthetic HOME and explicit private socket.
use cyberdeck_broker::jsjson;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Owned(Child);
impl Drop for Owned {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn rpc(peer: &mut BufReader<UnixStream>, id: u64, method: &str, params: Value) -> Value {
    let req = json!({"type":"request","id":id,"method":method,"params":params});
    writeln!(peer.get_mut(), "{}", jsjson::stringify(&req).unwrap()).unwrap();
    let mut line = String::new();
    peer.read_line(&mut line).unwrap();
    let response = jsjson::parse(&line).unwrap();
    assert_eq!(response["id"], id);
    response
}

#[test]
fn socket_pin_persists_across_restart_and_shadow_does_not_write() {
    let home = tempfile::Builder::new()
        .prefix("cd-p2-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = home.path().join("broker.sock");
    let state = home.path().join("state");
    let run = uuid::Uuid::new_v4().to_string();
    let timeout = Duration::from_secs(30);
    for (i, shadow) in [false, false, true].into_iter().enumerate() {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cyberdeck-broker"));
        cmd.env_clear()
            .env("HOME", home.path())
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(&state);
        if shadow {
            cmd.arg("--shadow");
        }
        let mut child = Owned(cmd.spawn().unwrap());
        let deadline = Instant::now() + timeout;
        let peer = loop {
            if let Ok(stream) = UnixStream::connect(&socket) {
                break stream;
            }
            assert!(child.0.try_wait().unwrap().is_none() && Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        peer.set_read_timeout(Some(timeout)).unwrap();
        peer.set_write_timeout(Some(timeout)).unwrap();
        let mut peer = BufReader::new(peer);
        let pin = json!({"runId":run,"pinned":!shadow});
        if shadow {
            assert_eq!(
                rpc(&mut peer, 1, "activity.pin", pin)["error"]["code"],
                "METHOD_NOT_FOUND"
            );
        } else if i == 0 {
            for (step, want) in [0, 1, 0, 1].into_iter().enumerate() {
                if step != 0 {
                    let params = json!({"runId":run, "pinned":want == 1});
                    assert_eq!(
                        rpc(&mut peer, 1, "activity.pin", params.clone())["result"],
                        params
                    );
                }
                assert_eq!(
                    rpc(&mut peer, 2, "activity.health", json!({}))["result"]["pinned"],
                    want
                );
                for (method, key) in [
                    ("activity.read", "runId"),
                    ("activity.readSession", "sessionId"),
                ] {
                    assert_eq!(
                        rpc(&mut peer, 3, method, json!({(key):run}))["result"]["health"]["pinned"],
                        want
                    );
                }
            }
        }
        assert_eq!(
            rpc(&mut peer, 2, "activity.health", json!({}))["result"]["pinned"],
            1
        );
        if i == 0 {
            let mut batch = String::new();
            for id in 1..=16 {
                let frame = json!({"type":"request","id":id,"method":"activity.pin",
                    "params":{"runId":run,"pinned":id % 2 == 1}});
                batch.push_str(&jsjson::stringify(&frame).unwrap());
                batch.push('\n');
            }
            peer.get_mut().write_all(batch.as_bytes()).unwrap();
            for id in 1..=16 {
                let mut line = String::new();
                peer.read_line(&mut line).unwrap();
                let reply = jsjson::parse(&line).unwrap();
                assert_eq!(reply["id"], id);
                assert_eq!(reply["result"]["pinned"], id % 2 == 1);
            }
            assert_eq!(
                std::fs::read(state.join("activity/activity-pins.json")).unwrap(),
                b"[]"
            );
            assert_eq!(
                rpc(
                    &mut peer,
                    17,
                    "activity.pin",
                    json!({"runId":run,"pinned":true})
                )["ok"],
                true
            );
        }
        assert_eq!(
            rpc(&mut peer, 3, "broker.shutdown", json!({}))["result"]["shuttingDown"],
            true
        );
        loop {
            if let Some(exit) = child.0.try_wait().unwrap() {
                assert!(exit.success());
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert_eq!(
        std::fs::read_to_string(state.join("events.jsonl"))
            .unwrap()
            .lines()
            .count(),
        4
    );
    assert_eq!(
        std::fs::read_to_string(state.join("activity/activity-pins.json")).unwrap(),
        format!("[\"{run}\"]")
    );
}
