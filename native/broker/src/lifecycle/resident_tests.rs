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
    let startup = tokio::task::spawn_blocking(move || Startup::recover(paths))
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
fn until(mut test: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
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
        until(|| {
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
        });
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
    let mut wire = fixture.start();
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
    until(|| root.join("proof").exists());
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
    wire.rpc("session.detach", target);
    fixture.shutdown(wire);
}
