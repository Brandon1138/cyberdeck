//! Host only. Never resolve or connect to the operator's per-uid socket.
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const LIMIT: Duration = Duration::from_secs(5);

struct Broker(Child);

impl Broker {
    fn start(home: &Path, state: &Path, socket: &Path) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_cyberdeck-broker"))
                .env_clear()
                .env("HOME", home)
                .arg("--socket-path")
                .arg(socket)
                .arg("--state-dir")
                .arg(state)
                .stdin(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn wait(&mut self, success: bool) -> String {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                let mut stderr = String::new();
                self.0
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut stderr)
                    .unwrap();
                assert_eq!(status.success(), success, "exit {status}: {stderr}");
                return stderr;
            }
            assert!(Instant::now() < deadline, "test broker did not exit");
            sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct Fixture {
    home: TempDir,
    state: PathBuf,
    socket: PathBuf,
}

type Client = BufReader<UnixStream>;

impl Fixture {
    fn new() -> Self {
        // Keep sockaddr_un short even on macOS with a long TMPDIR.
        let home = tempfile::Builder::new()
            .prefix("cd-r1-")
            .tempdir_in("/tmp")
            .unwrap();
        let state = home.path().join("state");
        let socket = home.path().join("broker.sock");
        Self {
            home,
            state,
            socket,
        }
    }

    fn connect(&self) -> Client {
        let deadline = Instant::now() + LIMIT;
        loop {
            match UnixStream::connect(&self.socket) {
                Ok(stream) => {
                    stream.set_read_timeout(Some(LIMIT)).unwrap();
                    stream.set_write_timeout(Some(LIMIT)).unwrap();
                    return BufReader::new(stream);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) =>
                {
                    assert!(
                        Instant::now() < deadline,
                        "test broker not listening: {error}"
                    );
                    sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("test connect failed: {error}"),
            }
        }
    }

    fn start(&self) -> (Broker, Client) {
        let broker = Broker::start(self.home.path(), &self.state, &self.socket);
        self.ready(broker)
    }

    fn ready(&self, broker: Broker) -> (Broker, Client) {
        let mut client = self.connect();
        let ready = rpc(&mut client, 1, "broker.status");
        assert_eq!(ready["ok"], true);
        assert_eq!(ready["result"]["healthy"], true);
        assert_eq!(ready["result"]["pid"], broker.0.id());
        (broker, client)
    }

    fn assert_events(&self, pid: u32, reason: &str) {
        let journal = fs::read_to_string(self.state.join("events.jsonl")).unwrap();
        let events: Vec<Value> = journal
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "broker.started");
        assert_eq!(
            events[0]["data"],
            json!({"socketPath":self.socket,"pid":pid})
        );
        assert_eq!(events[1]["type"], "broker.shutdown");
        assert_eq!(events[1]["data"], json!({"reason":reason,"pid":pid}));
        assert!(!self.socket.exists());
    }
}

fn read(client: &mut Client) -> Value {
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert!(line.ends_with('\n'), "missing complete reply: {line:?}");
    serde_json::from_str(&line).unwrap()
}

fn send(client: &mut Client, id: u64, method: &str) {
    let request = json!({"type":"request","id":id,"method":method,"params":{}});
    let mut line = cyberdeck_broker::jsjson::stringify(&request).unwrap();
    line.push('\n');
    client.get_mut().write_all(line.as_bytes()).unwrap();
}

fn rpc(client: &mut Client, id: u64, method: &str) -> Value {
    send(client, id, method);
    let response = read(client);
    assert_eq!(response["type"], "response");
    assert_eq!(response["id"], id);
    response
}

fn shutdown(broker: &mut Broker, client: &mut Client) {
    assert_eq!(
        rpc(client, 9, "broker.shutdown")["result"],
        json!({"shuttingDown":true})
    );
    assert!(broker.wait(true).is_empty());
    assert!(client.fill_buf().unwrap().is_empty());
}

#[test]
fn socket_private_bind_two_clients_recovery_and_shutdown() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.state).unwrap();
    fs::write(
        fixture.state.join("config.json"),
        r#"{"maxConcurrentWorkers":3}"#,
    )
    .unwrap();
    let (mut broker, mut a) = fixture.start();
    let mut b = fixture.connect();
    let stat = fs::symlink_metadata(&fixture.socket).unwrap();
    assert!(stat.file_type().is_socket());
    assert_eq!(stat.mode() & 0o777, 0o600);
    a.get_mut().write_all(b"not-json\n{\"type\":\"re").unwrap();
    assert_eq!(read(&mut a)["code"], "INVALID_FRAME");
    let status = rpc(&mut b, 7, "broker.status");
    assert_eq!(
        status["result"]["workers"],
        json!({"activeWorkers":0,"maxConcurrentWorkers":3})
    );
    a.get_mut()
        .write_all(b"quest\",\"id\":7,\"method\":\"bad\",\"params\":{}}\n")
        .unwrap();
    assert_eq!(
        read(&mut a),
        json!({"type":"response","id":7,"ok":false,
        "error":{"code":"METHOD_NOT_FOUND","message":"Unknown method bad"}})
    );
    assert_eq!(rpc(&mut a, 8, "broker.status")["result"], status["result"]);
    shutdown(&mut broker, &mut a);
    assert!(b.fill_buf().unwrap().is_empty());
    fixture.assert_events(broker.0.id(), "request");
}

#[test]
fn socket_stale_path_is_reclaimed_and_restart_releases_lock() {
    let fixture = Fixture::new();
    drop(UnixListener::bind(&fixture.socket).unwrap());
    assert!(fixture.socket.exists());
    for round in 0..2 {
        let mut broker = Broker::start(fixture.home.path(), &fixture.state, &fixture.socket);
        // The socket path already exists before reclaim. Wait for this child's
        // post-bind marker, never a successful probe against the old path.
        // Leave the actual status and shutdown RPCs single-shot.
        let deadline = Instant::now() + LIMIT;
        let journal = fixture.state.join("events.jsonl");
        loop {
            let bytes = match fs::read(&journal) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
                Err(error) => panic!("read startup journal: {error}"),
            };
            if bytes.ends_with(b"\n")
                && let Some(line) = bytes.split(|&c| c == b'\n').nth(round * 2)
                && let Ok(event) = serde_json::from_slice::<Value>(line)
                && event["type"] == "broker.started"
                && event["data"]["pid"] == broker.0.id()
            {
                break;
            }
            assert!(
                broker.0.try_wait().unwrap().is_none(),
                "broker exited during reclaim"
            );
            assert!(Instant::now() < deadline, "missing post-bind startup event");
            sleep(Duration::from_millis(10));
        }
        let (mut broker, mut client) = fixture.ready(broker);
        shutdown(&mut broker, &mut client);
        assert!(!fixture.socket.exists());
    }
}

#[test]
fn socket_failed_start_event_releases_listener_and_lock() {
    let f = Fixture::new();
    let events = f.state.join("events.jsonl");
    fs::create_dir_all(&events).unwrap();
    let mut broken = Broker::start(f.home.path(), &f.state, &f.socket);
    assert!(!broken.wait(false).is_empty());
    assert!(!f.socket.exists());
    fs::remove_dir(events).unwrap();
    let (mut broker, mut client) = f.start();
    shutdown(&mut broker, &mut client);
    f.assert_events(broker.0.id(), "request");
}

#[test]
fn socket_second_instance_refused_by_state_or_listener_preserves_first() {
    let f = Fixture::new();
    let (mut broker, mut client) = f.start();
    let alternate = f.home.path().join("other.sock");
    let mut contender = Broker::start(f.home.path(), &f.state, &alternate);
    assert!(
        contender
            .wait(false)
            .contains("A Cyberdeck broker is already starting or running")
    );
    assert!(!alternate.exists());
    let mut contender = Broker::start(f.home.path(), &f.home.path().join("other-state"), &f.socket);
    assert!(
        contender
            .wait(false)
            .contains("A Cyberdeck broker is already running")
    );
    assert_eq!(
        rpc(&mut f.connect(), 3, "broker.status")["result"]["pid"],
        broker.0.id()
    );
    shutdown(&mut broker, &mut client);
    f.assert_events(broker.0.id(), "request");
}

#[test]
fn socket_sigterm_and_sigint_drain_queued_reply_and_close_idle_peer() {
    for (signal, reason) in [(Signal::SIGTERM, "SIGTERM"), (Signal::SIGINT, "SIGINT")] {
        let f = Fixture::new();
        let (mut broker, mut client) = f.start();
        let mut idle = f.connect();
        assert_eq!(rpc(&mut idle, 3, "broker.status")["ok"], true);
        send(&mut client, 4, "broker.status");
        // Wait for the reply to be queued, but don't consume it until after the signal.
        let mut fds = [PollFd::new(client.get_ref().as_fd(), PollFlags::POLLIN)];
        assert_eq!(poll(&mut fds, 5000_u16).unwrap(), 1);
        kill(Pid::from_raw(broker.0.id() as i32), signal).unwrap();
        assert_eq!(read(&mut client)["id"], 4);
        assert!(broker.wait(true).is_empty());
        assert!(client.fill_buf().unwrap().is_empty());
        assert!(idle.fill_buf().unwrap().is_empty());
        f.assert_events(broker.0.id(), reason);
    }
}

#[test]
fn socket_shutdown_does_not_remove_replacement() {
    let fixture = Fixture::new();
    let (mut broker, mut client) = fixture.start();
    fs::remove_file(&fixture.socket).unwrap();
    fs::write(&fixture.socket, "replacement").unwrap();
    shutdown(&mut broker, &mut client);
    assert_eq!(fs::read_to_string(fixture.socket).unwrap(), "replacement");
}

#[test]
fn socket_status_while_256_other_clients_are_idle() {
    // Requires a host soft fd limit above 257 in both the driver and child.
    let f = Fixture::new();
    let (mut broker, first) = f.start();
    let mut idle = vec![first];
    for _ in 1..256 {
        let mut extra = f.connect();
        assert_eq!(rpc(&mut extra, 2, "broker.status")["ok"], true);
        idle.push(extra);
    }
    let mut probe = f.connect();
    assert_eq!(
        rpc(&mut probe, 257, "broker.status")["result"]["healthy"],
        true
    );
    assert_eq!(rpc(&mut idle[0], 258, "broker.status")["ok"], true);
    shutdown(&mut broker, &mut probe);
}

#[test]
fn socket_shutdown_and_status_in_one_write_then_eof() {
    let f = Fixture::new();
    let (mut broker, mut client) = f.start();
    client
        .get_mut()
        .write_all(
            concat!(
                "{\"type\":\"request\",\"id\":4,\"method\":\"broker.shutdown\",\"params\":{}}\n",
                "{\"type\":\"request\",\"id\":5,\"method\":\"broker.status\",\"params\":{}}\n"
            )
            .as_bytes(),
        )
        .unwrap();
    assert_eq!(
        read(&mut client),
        json!({"type":"response","id":4,"ok":true,"result":{"shuttingDown":true}})
    );
    let status = read(&mut client);
    assert_eq!(status["id"], 5);
    assert_eq!(status["result"]["healthy"], true);
    assert!(client.fill_buf().unwrap().is_empty());
    assert!(broker.wait(true).is_empty());
    f.assert_events(broker.0.id(), "request");
}
