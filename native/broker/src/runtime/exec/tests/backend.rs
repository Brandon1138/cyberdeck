use super::*;
pub(super) struct Context(pub(super) Value);
impl ContainerContexts for Context {
    fn prepare<'a>(&'a self, _: &'a ExecutionLaunchInput) -> Task<'a, Value> {
        Box::pin(async { Ok(self.0.clone()) })
    }
    fn get<'a>(&'a self, _: &'a Value) -> Task<'a, Option<Value>> {
        Box::pin(async { Ok(Some(self.0.clone())) })
    }
    fn release<'a>(&'a self, _: &'a Value) -> Task<'a> {
        Box::pin(async { Ok(()) })
    }
}
struct Docker {
    seen: Mutex<Vec<Vec<String>>>,
    inspection: Mutex<Value>,
    created: AtomicBool,
    process: Arc<Process>,
}
impl CommandRunner for Docker {
    fn run(&self, q: CommandRequest<'_>) -> std::result::Result<String, CommandFailure> {
        assert_eq!(q.executable, "docker");
        assert_eq!(q.timeout_ms, 60000);
        assert_eq!(q.max_buffer, 8 << 20);
        assert_eq!(q.env, Some(&client::environment()));
        let args = q.args;
        self.seen
            .lock()
            .push(args.iter().map(|s| s.to_string()).collect());
        Ok(match args[2] {
            "context" => {
                r#"[{"Name":"orbstack","Endpoints":{"docker":{"Host":"unix:///fixture.sock"}}}]"#
                    .into()
            }
            "info" => r#"{"NCPU":4,"MemTotal":4294967296,"MemoryLimit":true}"#.into(),
            "ps" => {
                if self.created.load(Ordering::Acquire) {
                    "b".repeat(64)
                } else {
                    String::new()
                }
            }
            "inspect" => encode(&json!([*self.inspection.lock()])).unwrap(),
            "image" => "1".into(),
            "run" if args.contains(&"NET_ADMIN") => {
                r#"{"version":1,"ipv4":"default-drop","ipv6":"default-drop"}"#.into()
            }
            "run" => "10.20.30.40".into(),
            "create" => {
                self.created.store(true, Ordering::Release);
                "b".repeat(64)
            }
            "stop" | "kill" => {
                self.inspection.lock()["State"]["Running"] = false.into();
                String::new()
            }
            "logs" => "log\n".into(),
            "rm" => {
                self.created.store(false, Ordering::Release);
                String::new()
            }
            _ => panic!("unexpected command"),
        })
    }
}
impl SessionRuntimeAdapter for Docker {
    fn create<'a>(&'a self, spec: &'a ProviderLaunchSpec, _: usize) -> Task<'a, RuntimeHandle> {
        Box::pin(async move {
            assert_eq!(spec.env, client::environment());
            let mut line = vec![spec.executable.clone()];
            line.extend(spec.args.clone());
            self.seen.lock().push(line);
            self.inspection.lock()["State"]["Running"] = true.into();
            Ok(self.process.clone() as RuntimeHandle)
        })
    }
}
pub(super) fn profile() -> ContainerProfile {
    ContainerProfile {
        image: format!("sha256:{}", "a".repeat(64)),
        cpus: 1.,
        memory_bytes: 268435456,
        slots: 1,
        network: "egress".into(),
    }
}
fn input(f: &Value, writable: bool) -> ExecutionLaunchInput {
    let mut identity = f["ref"].clone();
    for k in ["backendId", "workspaceId", "executor"] {
        identity.as_object_mut().unwrap().shift_remove(k);
    }
    let record = json!({"id":ID,"provider":"codex","cwd":"/source","sandbox":if writable{"workspace-write"}else{"read-only"}});
    ExecutionLaunchInput {
        identity,
        record,
        signal: CancellationToken::new(),
        request: json!({"executor":CONTAINER,"profile":"ordinary"}),
        launch: ProviderLaunchSpec {
            executable: "codex".into(),
            args: vec!["--".into(), "fixture".into()],
            cwd: "/workspace".into(),
            env: IndexMap::from([("TERM".into(), "xterm".into())]),
            transport: if writable {
                Transport::Pipe
            } else {
                Transport::Pty
            },
            ..Default::default()
        },
    }
}
fn setup(root: &Path, writable: bool) -> (Value, Arc<Docker>, OrbStackExecutor) {
    let f = golden(root)[if writable { "writable" } else { "readonly" }].take();
    let ctx = Arc::new(Context(f["context"].clone()));
    let docker = Arc::new(Docker {
        seen: Default::default(),
        inspection: Mutex::new(f["inspect"].clone()),
        created: AtomicBool::new(false),
        process: Default::default(),
    });
    let client = OrbStackClient::new("unix:///fixture.sock".into(), docker.clone()).unwrap();
    let backend = OrbStackExecutor::new(
        client,
        profile(),
        ctx,
        docker.clone(),
        root.join("evidence"),
        4567,
        Default::default(),
    )
    .unwrap();
    (f, docker, backend)
}
#[tokio::test]
async fn orbstack_full_command_sequences_launch_and_evidence_match_ts() {
    for writable in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (f, runner, b) = setup(root, writable);
        let clone = root.join("clones").join(EXEC);
        mkdir(&clone).unwrap();
        mkdir(&root.join("state")).unwrap();
        fs::write(clone.join("main.txt"), "selected\n").unwrap();
        let prepared = b.prepare(input(&f, writable)).await.unwrap();
        assert_eq!(
            encode(&prepared.reference).unwrap(),
            encode(&f["ref"]).unwrap()
        );
        assert_eq!(file(&root.join("creds/launch.json")), f["launch"]);
        let _guest = b.start(prepared, 1024).await.unwrap();
        if writable {
            assert_eq!(
                fs::read_to_string(root.join("creds/network-ready")).unwrap(),
                read(&root.join("creds/network-policy.json")).unwrap()["nonce"]
            );
            assert_eq!(
                read(&root.join("creds/network-evidence.json")).unwrap()["ipv6"],
                "default-drop"
            );
        }
        let r = f["ref"].clone();
        assert_eq!(b.stop(r.clone(), false).await.unwrap()["guestExitCode"], 7);
        assert_eq!(b.slots.snapshot()["running"], json!([]));
        let collection = b.collect(r.clone()).await.unwrap();
        let path = Path::new(&collection.manifest_ref);
        assert_eq!(mode(path), 0o600);
        let manifest = read(path).unwrap();
        assert_eq!(
            encode(&manifest["payload"]).unwrap(),
            encode(&f["payload"]).unwrap()
        );
        assert_eq!(
            manifest["sha256"],
            workspace::content_hash(encode(&f["payload"]).unwrap())
        );
        fs::write(path, "{}").unwrap();
        assert_eq!(
            b.destroy(r.clone()).await.unwrap_err().code,
            "CONTAINER_COLLECTION_UNVERIFIED"
        );
        fs::write(path, encode(&manifest).unwrap()).unwrap();
        b.destroy(r).await.unwrap();
        let calls = runner.seen.lock();
        assert_eq!(json!(*calls), f["commands"]);
    }
}
#[tokio::test]
async fn claude_auto_guest_refuses_a_writable_mount_for_read_only() {
    for writable in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (f, docker, backend) = setup(dir.path(), false);
        let mut req = input(&f, false);
        req.record["provider"] = "claude".into();
        req.launch.executable = "claude".into();
        req.launch.args = vec!["--permission-mode".into(), "auto".into()];
        {
            let mut inspection = docker.inspection.lock();
            let mount = inspection["Mounts"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|m| m["Destination"] == "/workspace")
                .unwrap();
            mount["RW"] = writable.into();
        }
        let result = backend.prepare(req).await;
        if writable {
            assert_eq!(result.err().unwrap().code, "CONTAINER_BOUNDARY_MISMATCH");
        } else {
            assert!(result.is_ok());
        }
        let calls = serde_json::to_string(&*docker.seen.lock()).unwrap();
        assert!(calls.contains("dst=/workspace,readonly"));
    }
}

#[tokio::test]
async fn refuses_foreign_resource_boundary_drift_and_unsupported_network() {
    let dir = tempfile::tempdir().unwrap();
    let (f, docker, mut b) = setup(dir.path(), false);
    b.profile.network = "none".into();
    assert_eq!(
        b.prepare(input(&f, false)).await.err().unwrap().code,
        "CONTAINER_NETWORK_PROFILE_UNSUPPORTED"
    );
    assert!(docker.seen.lock().is_empty());
    b.profile.network = "egress".into();
    docker.inspection.lock()["HostConfig"]["Privileged"] = true.into();
    assert_eq!(
        b.prepare(input(&f, false)).await.err().unwrap().code,
        "CONTAINER_BOUNDARY_MISMATCH"
    );
    assert_eq!(b.slots.snapshot()["running"], json!([]));
    docker.inspection.lock()["Config"]["Labels"]["cyberdeck.worker"] = "other".into();
    assert_eq!(
        b.inspect(f["ref"].clone()).await.unwrap()["state"],
        "unreachable"
    );
    assert_eq!(
        b.stop(f["ref"].clone(), true).await.unwrap_err().code,
        "CONTAINER_OWNERSHIP_MISMATCH"
    );
}
#[tokio::test]
async fn lost_attach_waits_for_guest_stop_and_delivers_inspected_exit_once() {
    let dir = tempfile::tempdir().unwrap();
    let (f, docker, b) = setup(dir.path(), false);
    let p = b.prepare(input(&f, false)).await.unwrap();
    let guest = b.start(p, 1024).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let (_, _sub) = guest.subscribe(Arc::new(move |event| tx.try_send(event).unwrap()));
    docker.process.kill(None).unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        exit,
        RuntimeEvent::Exit(ProcessExit {
            exit_code: 7,
            signal: None
        })
    ));
    assert!(rx.try_recv().is_err());
    assert_eq!(b.slots.snapshot()["running"], json!([]));
}
struct Allowed;
impl TrustGrant for Allowed {
    fn allows<'a>(&'a self, source: &'a str) -> Task<'a, bool> {
        Box::pin(async move { Ok(source.ends_with("/source")) })
    }
}
struct Active;
impl crate::runtime::gateway::ReportChannel for Active {
    fn active(&self, _: &crate::runtime::gateway::GatewayBinding) -> bool {
        true
    }
    fn submit(&self, _: Value) -> Task<'_, Value> {
        panic!()
    }
}
#[tokio::test]
async fn staged_context_trust_is_guest_only_and_release_revokes() {
    use crate::runtime::gateway::{Request, WorkerGateway};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let stage = root.join("staged");
    let expected = golden(&root)["staged"].take();
    let runner = Arc::new(Git::default());
    let secret = stage.join("dummy");
    atomic(&secret, "dummy").unwrap();
    let source = root.join("source");
    mkdir(&source).unwrap();
    fs::write(source.join("main.txt"), "selected\n").unwrap();
    let gateway = Arc::new(WorkerGateway::default());
    let ctx = BrokerContainerContexts {
        root: stage.clone(),
        config: json!({"credentialFiles":{"codex":secret}}),
        runner: runner.clone(),
        gateway: gateway.clone(),
        port: 1234,
        grant: Some(Arc::new(Allowed)),
    };
    let mut i = input(&golden(&root)["readonly"], false);
    i.record["cwd"] = json!(source);
    i.record["workspace"] = json!({"selectedInputs":[{"path":"main.txt","action":"write","sha256":workspace::content_hash("selected\n"),"executable":false}]});
    let c = ctx.prepare(&i).await.unwrap();
    i.identity["workspaceId"] = json!(source);
    i.identity["executor"] = CONTAINER.into();
    assert_eq!(ctx.get(&i.identity).await.unwrap().unwrap(), c);
    assert_eq!(json!(*runner.0.lock()), expected["git"]);
    assert_eq!(
        file(&stage.join(format!("contexts/{EXEC}.json"))),
        expected["context"]
    );
    let mut draft = i.record.clone();
    contexts::apply_workspace(&mut draft, &c);
    assert_eq!(draft["cwd"], expected["cwd"]);
    assert_eq!(
        encode(&draft["workspace"]).unwrap(),
        encode(&expected["workspace"]).unwrap()
    );
    let credentials = stage.join("credentials").join(ID);
    assert_eq!(file(&credentials.join("provider.json")), expected["auth"]);
    assert_eq!(file(&credentials.join("reporting-url")), expected["url"]);
    assert_eq!(mode(&credentials.join("reporting-token")), 0o600);
    let token = fs::read_to_string(credentials.join("reporting-token")).unwrap();
    let header = format!("Bearer {token}");
    let ready = || {
        gateway.handle(
            Request {
                method: "GET",
                url: "/v1/ready",
                origin: None,
                content_type: None,
                authorization: Some(&header),
                body: &[],
            },
            &Active,
        )
    };
    assert_eq!(ready().await.0, 200);
    let config = stage
        .join("provider-state")
        .join(ID)
        .join(".codex/config.toml");
    assert_eq!(file(&config), expected["trust"]);
    let body = fs::read_to_string(&config).unwrap();
    assert!(body.contains("/workspace") && !body.contains(source.to_str().unwrap()));
    ctx.release(&i.identity).await.unwrap();
    assert_eq!(ready().await.0, 401);
    assert!(secret.exists() && !credentials.exists());
    fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(&secret, &config).unwrap();
    assert_eq!(
        ctx.prepare(&i).await.unwrap_err().code,
        "CONTAINER_TRUST_PATH_REFUSED"
    );
    assert_eq!(fs::read_to_string(secret).unwrap(), "dummy");
}

#[tokio::test]
async fn socket_resize_uses_verified_endpoint_and_guest_id() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
    };
    struct Inspect(String);
    impl CommandRunner for Inspect {
        fn run(&self, q: CommandRequest<'_>) -> std::result::Result<String, CommandFailure> {
            assert_eq!(
                q.args,
                ["--context", "orbstack", "context", "inspect", "orbstack"]
            );
            Ok(
                encode(&json!([{"Name":"orbstack","Endpoints":{"docker":{"Host":self.0}}}]))
                    .unwrap(),
            )
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("d");
    let listener = UnixListener::bind(&socket).unwrap();
    let endpoint = format!("unix://{}", socket.display());
    let client = OrbStackClient::new(endpoint.clone(), Arc::new(Inspect(endpoint))).unwrap();
    let r = json!({"backendId":"a".repeat(64)});
    for status in [200, 409] {
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert!(request.len() < 1024);
                request.push(stream.read_u8().await.unwrap());
            }
            assert!(
                request.starts_with(
                    format!(
                        "POST /containers/{}/resize?w=80&h=24 HTTP/1.1\r\n",
                        "a".repeat(64)
                    )
                    .as_bytes()
                )
            );
            stream
                .write_all(
                    format!("HTTP/1.1 {status} test\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                )
                .await
                .unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(client.resize(&r, 80, 24), server)
        })
        .await
        .unwrap();
        if status == 200 {
            result.unwrap()
        } else {
            assert_eq!(result.unwrap_err().code, "CONTAINER_RESIZE_FAILED")
        }
    }
}

#[tokio::test]
async fn socket_configured_runtime_reconciles_then_drains() {
    let dir = tempfile::tempdir().unwrap();
    let (_, runner, _) = setup(dir.path(), false);
    let config = json!({"containerRuntime":{"endpoint":"unix:///fixture.sock","slots":1,"image":profile().image}});
    let mut options = RuntimeOptions::new(dir.path().into(), config, Arc::new(|_| None));
    options.runner = runner.clone();
    options.factory = runner.clone();
    options.submit = Some(Arc::new(|_| {
        Box::pin(async { panic!("unexpected submission") })
    }));
    let runtime = BrokerExecutionRuntime::open(options).await.unwrap();
    assert!(runtime.gateway_port.is_some());
    let health = runtime.health();
    assert_eq!(
        health["slots"],
        json!({"capacity":1,"queued":[],"running":[]})
    );
    assert_eq!(health["reachable"], true);
    assert_eq!(health["configured"], true);
    assert!(runner.seen.lock().is_empty());
    tokio::time::timeout(Duration::from_secs(3), runtime.close())
        .await
        .unwrap();
}

#[tokio::test]
async fn container_start_returns_plain_and_coded_error_pairs() {
    let oracle = parse(include_str!(
        "../../../../tests/oracles/fix-core/expected.json"
    ))
    .unwrap();
    for configured in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (_, docker, mut backend) = setup(dir.path(), false);
        backend.profile.network = "none".into();
        let store = ExecutionStore::open(dir.path().into(), Default::default(), None)
            .await
            .unwrap();
        let host = Arc::new(HostExecutor::new(docker.clone()));
        let mut assembly =
            SessionRuntimeAssembly::host(LiveRegistry::new(Arc::new(Effects), 1024, 60));
        let backend = Arc::new(backend) as Arc<dyn WorkerExecutionPort>;
        let executor = Arc::new(ExecutionCoordinator::new(
            store,
            host,
            configured.then_some(backend),
            None,
            json!({}),
            60000,
        ));
        executor.reachable.store(true, Ordering::Release);
        assembly.executions = Some(executor);
        let mut guest = json!({"id":ID,"provider":"codex","executor":CONTAINER,"generation":1,"cwd":"/source","sandbox":"read-only","kind":"worker"});
        let adapter = ContainerProviderAdapter {
            host: Arc::new(Provider("codex")),
            root: dir.path().into(),
            container_isolation: false,
            runner: Arc::new(Git::default()),
        };
        let plan = adapter.build_draft(&mut guest, None, false).unwrap();
        let e = assembly
            .spawn_prepared_launch(&adapter, &mut guest, plan, &())
            .await
            .err()
            .unwrap();
        let case = if configured { "network" } else { "unavailable" };
        assert_eq!(
            json!({"code":e.code,"message":e.message}),
            oracle["errors"][case]
        );
        assert!(!docker.created.load(Ordering::Acquire));
    }
}
