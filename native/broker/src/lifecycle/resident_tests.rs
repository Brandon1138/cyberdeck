//! Two distinct broker processes, the actual supervisor entrypoint, and an
//! isolated PTY child whose conversation exists only in shell variables.
use super::*;
use crate::{
    runtime::{
        LaunchPlan, ProviderLaunchSpec, ProviderSessionAdapter,
        process::resident::{Action, Manifest},
    },
    store::files::write_atomic_private_file,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::Path,
    process::{Child, Command},
    time::{Duration, Instant},
};
use uuid::Uuid;

struct Shell;
impl ProviderSessionAdapter for Shell {
    fn id(&self) -> &str {
        "codex"
    }
    fn build_launch_spec(
        &self,
        row: &Value,
        _: Option<&str>,
    ) -> crate::runtime::Result<LaunchPlan> {
        Ok(LaunchPlan {
            files: vec![],
            launch: ProviderLaunchSpec {
                executable: "/bin/sh".into(),
                cwd: row["cwd"].as_str().unwrap().into(),
                args: vec![
                    "-c".into(),
                    r#"
trap 'exit 0' TERM
echo $$ >> launches
printf '› Ask Codex to do anything\r\n? for shortcuts\r\n'
IFS= read -r first
: > received
while [ ! -f continue ]; do /bin/sleep .02; done
printf 'outage-%s\n' "$first"
: > alive
IFS= read -r second
printf '%s-%s-%s' "$$" "$first" "$second" > proof
printf 'fresh-%s-%s-%s\n' "$$" "$first" "$second"
: > proof-ready
while IFS= read -r line; do :; done
"#
                    .into(),
                ],
                ..Default::default()
            },
        })
    }
    fn build_resume_spec(&self, _: &Value) -> crate::runtime::Result<LaunchPlan> {
        panic!("replacement conversation")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "synthetic child entrypoint"]
async fn resident_broker_child() {
    let root = std::env::var_os("CD_RESIDENT_FIXTURE")
        .map(std::path::PathBuf::from)
        .unwrap();
    let paths = AppPaths {
        broker_socket_path: root.join("broker.sock"),
        app_state_directory: root.join("state"),
    };
    let startup = tokio::task::spawn_blocking(move || {
        if !root.join("drift").exists() {
            let mut startup = Startup::recover(paths)?;
            if root.join("selected").exists() && !root.join("continue").exists() {
                // The first broker records the observation through its own
                // writer. The replacement must observe the lost binding.
                let state = root.join("state");
                let shared = startup.methods.reads(Arc::new(ReadContext {
                    state_dir: state.clone(),
                }));
                shared
                    .coordination
                    .locked(&state, &shared, |journal| journal.append(connected()))
                    .unwrap();
            }
            return Ok(startup);
        }
        let log = root.join(JOURNAL);
        Startup::with_runtime(paths, |step| {
            if let RuntimeStep::Coordination(shared) = step {
                // In the replacement process only, force metadata to change
                // after the writer's fstat and before its fsync. No byte edits.
                let log = log.clone();
                *shared.publication.get().unwrap().before_sync.lock() = Some(Box::new(move || {
                    let file = fs::File::open(&log)?;
                    if file.metadata()?.modified()? != std::time::UNIX_EPOCH {
                        file.set_modified(std::time::UNIX_EPOCH)?;
                    }
                    Ok(())
                }));
            }
        })
    })
    .await
    .unwrap()
    .unwrap();
    startup
        .methods
        .runtime()
        .unwrap()
        .register_adapter(Arc::new(Shell));
    startup.listen(BrokerServer::bind).await.unwrap();
}
fn until(test: impl FnMut() -> bool) {
    until_timeout(10, test);
}
fn until_timeout(seconds: u64, mut test: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(seconds);
    while !test() {
        assert!(Instant::now() < end, "fixture timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}
struct Fixture<'a> {
    root: &'a Path,
    child: Option<Child>,
}
impl Drop for Fixture<'_> {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(m) = Manifest::load(&self.root.join("state"), &self.root.join("broker.sock")) {
            let _ = m.probe(Action::Stop, None);
        }
    }
}
struct Wire(BufReader<UnixStream>);
impl Wire {
    fn send(&mut self, frame: Value) {
        writeln!(self.0.get_mut(), "{frame}").unwrap();
    }
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.send(json!({"type":"request","id":1,"method":method,"params":params}));
        loop {
            let mut line = String::new();
            assert!(self.0.read_line(&mut line).unwrap() > 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["type"] == "output" {
                continue;
            }
            assert_eq!(frame["ok"], true, "{method} failed: {frame}");
            return frame["result"].clone();
        }
    }
    fn input(&mut self, id: &Value, body: &str) {
        self.send(json!({"type":"input","sessionId":id,"data":STANDARD.encode(body)}));
    }
}
impl Fixture<'_> {
    fn start(&mut self) -> Wire {
        let root = self.root;
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.env_clear()
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("PATH", root)
            .env("CODEX_HOME", root.join("codex"))
            .env("CD_RESIDENT_FIXTURE", root)
            .env("CYBERDECK_BROKER_SOCKET", root.join("broker.sock"))
            .current_dir(root)
            .args([
                "--exact",
                "lifecycle::resident_tests::resident_broker_child",
                "--ignored",
                "--nocapture",
            ]);
        self.child = Some(cmd.spawn().unwrap());
        // bind(2) makes the pathname visible before listen(2) can accept a connection.
        let mut connected = None;
        until_timeout(
            if root.join("drift").exists() || root.join("selected").exists() {
                180
            } else {
                10
            },
            || {
                assert!(
                    self.child.as_mut().unwrap().try_wait().unwrap().is_none(),
                    "fixture failed before listen"
                );
                match UnixStream::connect(root.join("broker.sock")) {
                    Ok(stream) => {
                        connected = Some(stream);
                        true
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        false
                    }
                    Err(error) => panic!("fixture connect failed: {error}"),
                }
            },
        );
        let stream = connected.unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Wire(BufReader::new(stream))
    }
    fn shutdown(&mut self, mut wire: Wire) {
        wire.rpc("broker.shutdown", json!({}));
        drop(wire);
        until(|| self.child.as_mut().unwrap().try_wait().unwrap().is_some());
        assert!(self.child.take().unwrap().wait().unwrap().success());
    }
}

#[test]
fn separate_broker_outage_preserves_conversation() {
    outage(None, false);
}

#[test]
fn startup_liveness_survives_timestamp_drift() {
    outage(Some(0), false);
}

#[test]
#[ignore = "generates a 337 MB synthetic coordination journal, use --release"]
fn scaled_startup_liveness_survives_timestamp_drift() {
    outage(Some(337_000_000), false);
}

#[test]
fn sqlite_startup_disconnect_preserves_conversation() {
    outage(Some(0), true);
}

#[test]
#[ignore = "imports 337 MB of v1 history and recovers from SQLite, use --release"]
fn scaled_sqlite_startup_disconnect_preserves_conversation() {
    outage(Some(337_000_000), true);
}

const JOURNAL: &str = "state/orchestration/worker-coordination-v1.jsonl";

const WHEN: &str = "2026-12-15T00:00:00.000Z";

fn connected() -> Value {
    json!({"schemaVersion":1,"recordType":"worker-coordination.transaction",
        "transactionId":Uuid::new_v4(),"persistedAt":WHEN,
        "liveness":[{"controller":{"controllerId":"fixture","familyId":"fixture",
        "scope":{"kind":"fleet","scopeId":"fleet"}},"state":"connected","observedAt":WHEN,
        "reason":"fixture","session":{"sessionId":Uuid::new_v4(),"generation":1}}]})
}

fn seed_recovery(root: &Path, bytes: u64, sqlite: bool) -> u64 {
    let path = root.join(JOURNAL);
    let mut file = crate::store::files::open_private_append_file(&path).unwrap();
    // A vanished binding requires one startup disconnect even with no workers.
    // Include old sparse v1 envelopes with enough retained receipts to exercise
    // real replay without compacting away the workload.
    let mut row = connected();
    if !sqlite {
        writeln!(file, "{row}").unwrap();
    }
    row["liveness"] = json!([]);
    row["receipts"] = json!([{"mutationId":"seed","operation":"event-submit",
        "recordedAt":WHEN,"result":"x".repeat(8192)}]);
    let template = row.to_string();
    let transaction = row["transactionId"].as_str().unwrap();
    let mut length = file.metadata().unwrap().len();
    while length < bytes {
        let line = template
            .replace(transaction, &Uuid::new_v4().to_string())
            .replace("seed", &format!("seed-{length}"));
        writeln!(file, "{line}").unwrap();
        length += line.len() as u64 + 1;
    }
    crate::store::files::sync_and_close(file).unwrap();
    if !sqlite {
        fs::write(root.join("drift"), []).unwrap();
    }
    length
}

fn outage(seed: Option<u64>, sqlite: bool) {
    let tmp = tempfile::Builder::new()
        .prefix("cd-pty-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = tmp.path();
    // Require a genuine bound socket. In-process fixtures have their own tests.
    drop(
        std::os::unix::net::UnixListener::bind(root.join("probe.sock"))
            .expect("requires local AF_UNIX bind"),
    );
    let state = root.join("state");
    // Select offline before either broker starts. An outstanding supervised
    // handoff intentionally forbids a store transition, even between PIDs.
    let mut cut = None;
    if sqlite {
        crate::store::files::ensure_private_directory(&state).unwrap();
        cut = seed.map(|bytes| seed_recovery(root, bytes, true));
        maintain_coordination(&state, "activate").unwrap();
        fs::write(root.join("selected"), []).unwrap();
    }
    let mut fixture = Fixture { root, child: None };
    let mut wire = fixture.start();
    let request = Uuid::new_v4();
    write_atomic_private_file(
        &root.join(format!("state/maintenance-{request}.operator")),
        std::process::id().to_string(),
    )
    .unwrap();
    wire.rpc(
        "strigoi.configure",
        json!({"provider":"codex","cwd":root,"model":"gpt-5.6-sol","mutationId":Uuid::new_v4()}),
    );
    until(|| wire.rpc("strigoi.inspect", json!({}))["readiness"] == "passive");
    let before = wire.rpc("strigoi.inspect", json!({}));
    let id = &before["runtime"]["id"];
    let target = json!({"sessionId":id});
    wire.rpc("session.attach", target.clone());
    wire.input(id, "alpha\n");
    until(|| root.join("received").exists());
    wire.rpc("session.detach", target.clone());
    let prepare = wire.rpc(
        "strigoi.maintenance",
        json!({"action":"prepare","requestId":request}),
    );
    assert_eq!(prepare["phase"], "detached", "{prepare}");
    assert_eq!(prepare["ready"], true);
    fixture.shutdown(wire);
    fs::write(root.join("continue"), []).unwrap();
    until(|| root.join("alive").exists());
    if sqlite {
        assert!(matches!(
            maintain_coordination(&state, "downgrade"),
            Err(BrokerError::Store(crate::store::StoreError::Changed(
                "Resolve pending broker maintenance before changing the coordination store"
            )))
        ));
    } else {
        cut = seed.map(|bytes| seed_recovery(root, bytes, false));
    }
    let start = Instant::now();
    let mut wire = fixture.start();
    let listen = start.elapsed();
    // Pin the pre-adoption boundary while holding the same journal lock
    // as the broker. A concurrent resident update can change the DB at any
    // time after listen. Do the independent full scan only after shutdown.
    let path = root.join(JOURNAL);
    let selected = || crate::store::coordination_write::sqlite::selected(&path);
    let boundary = if sqlite {
        Some(
            crate::store::files::with_journal_exclusivity(&path, || {
                let selection = selected()?.unwrap();
                let db = selection.reader(&path)?;
                let rows = db.len();
                db.close()?;
                Ok((selection, rows))
            })
            .unwrap(),
        )
    } else {
        None
    };
    if !sqlite && let Some(cut) = cut {
        use std::io::{Seek, SeekFrom};
        eprintln!("replayed {cut} bytes to listen in {:?}", listen);
        let mut file = fs::File::open(root.join(JOURNAL)).unwrap();
        assert_eq!(
            file.metadata().unwrap().modified().unwrap(),
            std::time::UNIX_EPOCH
        );
        file.seek(SeekFrom::Start(cut)).unwrap();
        let recovered = BufReader::new(file)
            .lines()
            .filter(|line| {
                let row: Value = serde_json::from_str(line.as_ref().unwrap()).unwrap();
                row["liveness"][0]["controller"]["controllerId"] == "fixture"
                    && row["liveness"][0]["state"] == "disconnected"
                    && row["receipts"][0]["operation"] == "liveness"
            })
            .count();
        assert_eq!(recovered, 1);
    }
    let adopt = wire.rpc(
        "strigoi.maintenance",
        json!({"action":"adopt","requestId":request}),
    );
    assert_eq!(adopt["phase"], "attached", "{adopt}");
    assert_eq!(adopt["ready"], true);
    for field in ["sessionId", "incarnation", "generation", "supervisorPid"] {
        assert_eq!(adopt[field], prepare[field]);
    }
    assert_ne!(adopt["brokerPid"], prepare["brokerPid"]);
    let attach = wire.rpc("session.attach", target.clone());
    let replay = STANDARD.decode(attach["data"].as_str().unwrap()).unwrap();
    assert!(String::from_utf8_lossy(&replay).contains("outage-alpha"));
    wire.input(id, "beta\n");
    // Observe new output on the replacement socket, not a fixture side effect.
    let expected = format!("fresh-{}-alpha-beta", before["runtime"]["pid"]);
    let mut response = Vec::new();
    while !String::from_utf8_lossy(&response).contains(&expected) {
        let mut line = String::new();
        assert!(wire.0.read_line(&mut line).unwrap() > 0);
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["type"], "output");
        assert_eq!(&frame["sessionId"], id);
        response.extend(STANDARD.decode(frame["data"].as_str().unwrap()).unwrap());
        assert!(response.len() < 64 * 1024);
    }
    let fresh = start.elapsed();
    until(|| root.join("proof-ready").exists());
    assert_eq!(
        fs::read_to_string(root.join("proof")).unwrap(),
        format!("{}-alpha-beta", before["runtime"]["pid"])
    );
    assert_eq!(
        fs::read_to_string(root.join("launches"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    if let Some(bytes) = cut {
        eprintln!(
            "BROKER_OUTAGE {}",
            json!({
                "mode":if sqlite {"sqlite"} else {"jsonl-drift"},
                "seed_bytes":bytes, "listen_ms":listen.as_secs_f64()*1e3,
                "fresh_ms":fresh.as_secs_f64()*1e3
            })
        );
    }
    if sqlite {
        assert!(maintain_coordination(&state, "downgrade").is_err());
    }
    wire.rpc("session.detach", target);
    fixture.shutdown(wire);
    if let Some((selection, at_listen)) = boundary {
        assert_eq!(selected().unwrap(), Some(selection.clone()));
        let db = selection.reader(&path).unwrap();
        let mut recovered = 0;
        db.validate_rows(|_, n, row| {
            if row["liveness"][0]["controller"]["controllerId"] == "fixture"
                && row["liveness"][0]["state"] == "disconnected"
            {
                assert_eq!(row["receipts"][0]["operation"], "liveness");
                assert!(n <= at_listen, "disconnect must precede adoption");
                recovered += 1;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(recovered, 1);
    }
}
