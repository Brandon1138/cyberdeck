use super::*;
use crate::providers::commands::CommandFailure;
use bytes::Bytes;
use nix::sys::signal::Signal;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::atomic::{AtomicBool, Ordering},
};
mod backend;
mod lifecycle;
mod parity;
mod recovery;

const ID: &str = "11111111-1111-4111-8111-111111111111";
const BROKER: &str = "22222222-2222-4222-8222-222222222222";
const EXEC: &str = "33333333-3333-4333-8333-333333333333";
fn golden(root: &Path) -> Value {
    parse(
        &include_str!("../../../tests/oracles/rt-exec/golden.json")
            .replace("@ROOT@", &root.to_string_lossy()),
    )
    .unwrap()
}
fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o777
}
fn file(path: &Path) -> Value {
    json!({"body":fs::read_to_string(path).unwrap(),"mode":mode(path)})
}
#[derive(Default)]
struct Git(Mutex<Vec<Vec<String>>>);
impl CommandRunner for Git {
    fn run(&self, q: CommandRequest<'_>) -> std::result::Result<String, CommandFailure> {
        let args = q.args;
        self.0.lock().push(
            std::iter::once(q.executable)
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect(),
        );
        if q.executable == "/usr/bin/git" {
            assert_eq!(q.max_buffer, 64 << 20);
            assert_eq!(q.timeout_ms, 30000);
            assert_eq!(q.env, Some(&git::trusted_git_environment()));
        } else {
            assert_eq!(q.executable, "git");
            assert!(q.env.is_none())
        }
        if args.contains(&"clone") {
            fs::create_dir(Path::new(args.last().unwrap()).join(".git")).unwrap()
        }
        Ok(if args.contains(&"ls-files") {
            "main.txt\0".into()
        } else if args.contains(&"--absolute-git-dir") {
            Path::new(args[1])
                .parent()
                .unwrap()
                .join("admin")
                .to_string_lossy()
                .into_owned()
        } else if args.contains(&"--verify") {
            "d".repeat(40)
        } else if q.executable == "/usr/bin/git" && args.contains(&"--show-toplevel") {
            args[2].into()
        } else {
            String::new()
        })
    }
}
#[test]
fn git_and_manifest_match_ts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fixture = golden(root);
    let runner = Arc::new(Git::default());
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let data = b"selected\n";
    fs::write(source.join("main.txt"), data).unwrap();
    let inputs=workspace::read_selected_inputs(&source,&[json!({"action":"write","path":"main.txt","sha256":workspace::content_hash(data),"executable":false})]).unwrap();
    let clones = root.join("clones");
    let provision = workspace::PrivateCloneProvisioner {
        runner: runner.as_ref(),
        root: &clones,
    };
    provision
        .provision(EXEC, &source, &"d".repeat(40), "worker/foo", &inputs)
        .unwrap();
    assert_eq!(
        file(&clones.join(format!("{EXEC}.manifest.json"))),
        fixture["clone"]
    );
    assert_eq!(
        file(&clones.join(EXEC).join("main.txt")),
        json!({"body":"selected\n","mode":384})
    );
    fs::create_dir(root.join("admin")).unwrap();
    fs::create_dir(source.join("node_modules")).unwrap();
    let p = git::GitWorktreeProvisioner(runner.clone());
    let request = json!({"cwd":source,"sessionId":ID,"workspace":{"repositoryPath":source,"branch":"worker/Foo_A","baseRef":"HEAD","provisioning":"cyberdeck-provisioned","writableRoots":[]}});
    let result = p.provision(&request).unwrap();
    assert_eq!(
        encode(&result).unwrap(),
        encode(&fixture["provisioned"]).unwrap()
    );
    let provenance = root.join("admin/cyberdeck-provenance.json");
    let timestamp = read(&provenance).unwrap()["createdAt"].take();
    let body = fs::read_to_string(provenance)
        .unwrap()
        .replace(text(&timestamp), "CLOCK");
    assert_eq!(body, fixture["provenance"]);
    p.discard(&result["workspace"]);
    let probe = git::GitWorkspaceProbe(runner.clone());
    let s = source.to_str().unwrap();
    probe.git_common_directory(s);
    probe.worktree_root(s);
    probe.checked_out_branch(s);
    assert!(probe.ref_resolves(s, "main"));
    probe.is_bare_repository(s);
    probe.primary_worktree(s);
    assert_eq!(json!(*runner.0.lock()), fixture["git"]);
    assert_eq!(
        encode(&json!(git::trusted_git_environment())).unwrap(),
        encode(&fixture["env"]).unwrap()
    );
}
#[test]
fn workspace_refuses_escapes_dirty_input_and_foreign_staging() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("main.txt"), "unselected").unwrap();
    let runner = Git::default();
    let clones = tmp.path().join("clones");
    let p = workspace::PrivateCloneProvisioner {
        runner: &runner,
        root: &clones,
    };
    let create = || p.provision(EXEC, &source, &"d".repeat(40), "worker/foo", &[]);
    assert_eq!(create().unwrap_err().code, "WORKSPACE_DIRTY_INPUT_REQUIRED");
    let staging = clones.join(format!("{EXEC}.preparing"));
    assert!(!staging.exists());
    fs::create_dir(&staging).unwrap();
    assert!(create().is_err());
    assert!(staging.exists());
    for name in ["/abs", ".git/config", "../b", "x//y", "x\\y", "a/./b"] {
        assert!(workspace::safe_relative_path(name).is_err())
    }
    std::os::unix::fs::symlink("../outside", source.join("link")).unwrap();
    assert_eq!(
        workspace::workspace_manifest(&source, 1024, false)
            .unwrap_err()
            .code,
        "WORKSPACE_SYMLINK_ESCAPE"
    );
    assert_eq!(
        workspace::workspace_manifest(&source, 1024, true)
            .unwrap()
            .len(),
        2
    );
}
#[test]
fn access_only_and_egress_match_ts() {
    let tmp = tempfile::tempdir().unwrap();
    let f = golden(tmp.path());
    let path = tmp.path().join("login");
    let body = json!({"auth_mode":"chatgpt","tokens":{"access_token":"fixture.eyJleHAiOjQxMDI0NDQ4MDB9.fake","id_token":"id","account_id":"account","refresh_token":"never-export"}});
    atomic(&path, encode(&body).unwrap()).unwrap();
    let auth = json!({"kind":"codex-subscription","authFile":path});
    let resolve = |time| {
        credentials::resolve_container_credential(&Git::default(), "codex", &auth, 60000, time)
    };
    assert_eq!(
        encode(&resolve(0).unwrap()).unwrap(),
        encode(&f["auth"]).unwrap()
    );
    assert_eq!(
        resolve(4_102_444_800_000).unwrap_err().code,
        "CONTAINER_SUBSCRIPTION_LOGIN_EXPIRED"
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        resolve(0).unwrap_err().code,
        "CONTAINER_CREDENTIAL_FILE_NOT_PRIVATE"
    );
    for test in f["addresses"].as_array().unwrap() {
        assert_eq!(
            network::public_worker_address(text(&test[0])),
            test[1].as_bool().unwrap()
        )
    }
    for test in f["targets"].as_array().unwrap() {
        assert_eq!(
            network::permitted_connect_target(text(&test[0])),
            test[1].as_str()
        )
    }
}
struct Provider(&'static str);
impl ProviderSessionAdapter for Provider {
    fn id(&self) -> &str {
        self.0
    }
    fn build_launch_spec(&self, _: &Value, _: Option<&str>) -> Result<LaunchPlan> {
        panic!("host launch")
    }
    fn build_resume_spec(&self, _: &Value) -> Result<LaunchPlan> {
        panic!("host resume")
    }
}
#[test]
fn guest_launch_and_resume_match_ts() {
    let tmp = tempfile::tempdir().unwrap();
    let f = golden(tmp.path());
    for case in f["specs"].as_array().unwrap() {
        let r = &case["session"];
        let name = if r["provider"] == "codex" {
            "codex"
        } else {
            "claude"
        };
        let a = ContainerProviderAdapter {
            host: Arc::new(Provider(name)),
            root: tmp.path().into(),
            container_isolation: true,
            runner: Arc::new(Git::default()),
        };
        let binding = json!({"sessionId":ID,"provider":name,"nativeSessionId":BROKER,"relativePath":"fixture.jsonl"});
        atomic(
            &tmp.path().join(format!("native-bindings/{ID}.json")),
            encode(&binding).unwrap(),
        )
        .unwrap();
        let p = if case["resume"] == true {
            a.build_resume_spec(r)
        } else {
            a.build_launch_spec(r, Some("hello"))
        }
        .unwrap();
        assert_eq!(case["args"], json!(p.launch.args));
        assert_eq!(case["cwd"], json!(p.launch.cwd));
        assert_eq!(case["executable"], p.launch.executable);
        assert_eq!(
            encode(&case["env"]).unwrap(),
            encode(&json!(p.launch.env)).unwrap()
        );
        if name == "claude" {
            assert_eq!(p.files.len(), 1);
            let file = &p.files[0];
            assert_eq!(
                file.path,
                tmp.path()
                    .join(format!("credentials/{ID}/launch/{ID}/mcp-config.json"))
            );
            assert_eq!(file.body.as_ref(), text(&f["mcp"]["body"]).as_bytes());
            assert_eq!(file.mode, f["mcp"]["mode"].as_u64().unwrap() as u32);
        }
    }
}

#[derive(Default)]
struct Process {
    listeners: Arc<Mutex<IndexMap<Uuid, Sink>>>,
}
impl ProviderSessionTerminal for Process {
    fn write(&self, _: Bytes) -> Result<()> {
        Ok(())
    }
    fn snapshot(&self) -> Bytes {
        Bytes::new()
    }
}
impl SessionRuntime for Process {
    fn pid(&self) -> u32 {
        12
    }
    fn resize(&self, _: u16, _: u16) -> Result<()> {
        Ok(())
    }
    fn kill(&self, _: Option<Signal>) -> Result<()> {
        let sinks = self.listeners.lock().values().cloned().collect::<Vec<_>>();
        for sink in sinks {
            sink(RuntimeEvent::Exit(ProcessExit {
                exit_code: 0,
                signal: None,
            }))
        }
        Ok(())
    }
    fn subscribe(&self, s: Sink) -> (Bytes, Subscription) {
        let key = Uuid::new_v4();
        self.listeners.lock().insert(key, s);
        let map = Arc::downgrade(&self.listeners);
        (
            Bytes::new(),
            Subscription::new(move || {
                if let Some(m) = map.upgrade() {
                    m.lock().shift_remove(&key);
                }
            }),
        )
    }
}
struct Effects;
impl SessionEffects for Effects {
    fn apply(&self, _: Effect) -> Task<'_> {
        Box::pin(async { Ok(()) })
    }
    fn stage(&self, _: Stage, _: LiveSession, _: u64) -> Task<'_, bool> {
        Box::pin(async { Ok(true) })
    }
}
