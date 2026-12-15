//! Replay the real TS handlers and stores' checked-in operations. Expected
//! JSONL is opaque UTF-8, never reserialized or sorted in the comparison.
use cyberdeck_broker::{
    jsjson,
    methods::control::ControlMethods,
    projection::context::ReadContext,
    protocol::{MethodResult, RpcError},
    store::{
        self,
        artifacts::ArtifactStore,
        control_leases::WorktreeLeaseManager,
        jobs::{JobControlPlane, Sources},
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

const NOW: &str = "2026-12-15T00:00:00.123Z";
fn sources() -> Sources {
    let next = AtomicUsize::new(100);
    Sources::new(
        || NOW.into(),
        move || {
            format!(
                "10000000-0000-4000-8000-{:012}",
                next.fetch_add(1, Ordering::Relaxed)
            )
        },
    )
}
fn seed(root: &Path, fixture: &str) -> Value {
    let fixture = jsjson::parse(&fixture.replace("$STATE", root.to_str().unwrap())).unwrap();
    for row in fixture["before"].as_array().unwrap() {
        let path = root.join(row["path"].as_str().unwrap());
        if let Some(body) = row["body"].as_str() {
            fs::write(&path, body).unwrap()
        } else {
            fs::create_dir(&path).unwrap()
        }
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(row["mode"].as_u64().unwrap() as u32),
        )
        .unwrap();
    }
    fixture
}
fn tree(root: &Path, dir: &Path, out: &mut Vec<Value>) {
    for item in fs::read_dir(dir).unwrap() {
        let path = item.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        let mut row = json!({"path":path.strip_prefix(root).unwrap(),"mode":meta.permissions().mode()&0o7777});
        if meta.is_dir() {
            tree(root, &path, out)
        } else {
            assert!(meta.is_file());
            row["body"] = fs::read_to_string(path).unwrap().into();
        }
        out.push(row);
    }
}
fn check_tree(root: &Path, fixture: &Value) {
    let mut actual = vec![];
    tree(root, root, &mut actual);
    actual.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let expected = fixture["after"].as_array().unwrap();
    assert_eq!(actual.len(), expected.len());
    for (a, e) in actual.iter().zip(expected) {
        assert_eq!(a["path"], e["path"]);
        assert_eq!(a["mode"], e["mode"], "mode for {}", e["path"]);
        assert_eq!(a["body"], e["body"], "contents for {}", e["path"]);
    }
}
fn check(call: &Value, outcome: MethodResult) {
    match outcome {
        Ok(v) => {
            assert!(call.get("result").is_some(), "unexpected success on {call}");
            assert_eq!(
                jsjson::stringify(&v).unwrap(),
                jsjson::stringify(&call["result"]).unwrap(),
                "{}",
                call["method"]
            );
        }
        Err(e) => assert_eq!(
            json!({"code":e.code,"message":e.message}),
            call["error"],
            "{}",
            call["method"]
        ),
    }
}
fn rpc(e: store::StoreError) -> RpcError {
    RpcError::new(e.code(), e.to_string())
}
struct Accept(Option<Value>);
impl store::jobs::Adapter for Accept {
    fn dispatch(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn cancel(&self, request: &Value) -> store::Result<Value> {
        Ok(self
            .0
            .clone()
            .unwrap_or_else(|| json!({"accepted":true,"jobId":request["jobId"]})))
    }
}

fn replay_fixture(name: &str, bytes: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let fixture = seed(&root, bytes);
    let source = sources();
    let service = ControlMethods::for_state(
        Arc::new(ReadContext {
            state_dir: root.clone(),
        }),
        source.clone(),
    );
    let mut leases = WorktreeLeaseManager::new(&root, source.clone());
    let artifacts = ArtifactStore::new(&root).with_sources(source.clone());
    let mut plane = None;
    let alias = name == "alias";
    let blobs = root.join("artifacts/sha256");
    if alias {
        let mut recovered = JobControlPlane::new(&root, &Value::Null, source.clone());
        recovered.recover().unwrap();
        plane = Some(recovered);
    }
    for call in fixture["calls"].as_array().unwrap() {
        let p = &call["params"];
        let method = call["method"].as_str().unwrap();
        let outcome = match method {
            "acquire" | "conflict" => leases.acquire(p),
            "renew" => leases.renew(p, None),
            "recover" => {
                leases = WorktreeLeaseManager::new(&root, source.clone());
                leases.recover().map(Value::Array)
            }
            "resolve" => leases.resolve_orphan(p, true),
            "put" => artifacts.put(p["content"].as_str().unwrap().as_bytes(), p),
            "get" | "corrupt" => {
                let id = p.as_str().unwrap();
                if method == "corrupt" {
                    let stored = artifacts.get(id).unwrap();
                    fs::write(
                        stored.descriptor["content"]["path"].as_str().unwrap(),
                        "Alpha\n🦀\0",
                    )
                    .unwrap();
                }
                artifacts.get(id).map(|a|json!({"descriptor":a.descriptor,"content":String::from_utf8(a.content).unwrap(),"logicalKind":a.logical_kind}))
            }
            "reconcile" => {
                if alias {
                    fs::rename(&blobs, root.join("blobs")).unwrap();
                    std::os::unix::fs::symlink("../blobs", &blobs).unwrap();
                }
                plane.as_mut().unwrap().scheduler.set_open(true);
                plane
                    .as_mut()
                    .unwrap()
                    .reconcile(&mut leases, &artifacts, &Default::default())
            }
            "restart" => {
                let mut recovered = JobControlPlane::new(&root, &Value::Null, source.clone());
                recovered.recover().unwrap();
                let rows = recovered.snapshots().into_values().collect();
                plane = Some(recovered);
                Ok(Value::Array(rows))
            }
            "job.list" => Ok(Value::Array(
                plane.as_ref().unwrap().snapshots().into_values().collect(),
            )),
            "job.get" => Ok(plane
                .as_ref()
                .unwrap()
                .snapshot(p["jobId"].as_str().unwrap())
                .unwrap()),
            "job.acknowledgeReport" if plane.is_some() => plane
                .as_mut()
                .unwrap()
                .acknowledge(p["jobId"].as_str().unwrap()),
            "adapter.cancel" => {
                let plane = plane.as_mut().unwrap();
                plane.register_adapter("codex", Box::new(Accept(Some(p.clone()))));
                plane.cancel("10000000-0000-4000-8000-000000000100", None)
            }
            "job.submit" => {
                let plane = plane.get_or_insert_with(|| {
                    let config = json!({"budget":{"maxTotalTokens":10},"concurrency":{"maxConcurrentJobs":1}});
                    let mut plane = JobControlPlane::new(&root, &config, source.clone());
                    if matches!(name, "measured" | "rejected" | "cancellation") {
                        plane.register_adapter("codex", Box::new(Accept(None)));
                    }
                    plane.recover().unwrap();
                    plane.scheduler.set_open(name != "quarantine");
                    plane
                });
                // method-context.ts applies the operator's worker-mode preference first.
                let mut request = p.clone();
                request["request"]["workerMode"] = "normal".into();
                plane.submit(&request)
            }
            "job.delegate" => plane.as_mut().unwrap().delegate(p),
            "control.queue" => Ok(plane.as_ref().unwrap().scheduler.snapshot()),
            "control.budget" => Ok(plane.as_ref().unwrap().budgets.report()),
            "job.report" if plane.is_some() => plane.as_mut().unwrap().report(&p["report"]),
            _ => {
                check(call, service.call(method, p));
                continue;
            }
        };
        check(call, outcome.map_err(rpc));
    }
    if alias {
        fs::remove_file(&blobs).unwrap();
        fs::rename(root.join("blobs"), &blobs).unwrap();
    }
    check_tree(&root, &fixture)
}
macro_rules! oracle {
    ($($name:ident),*)=>{$(
        #[test]
        fn $name(){replay_fixture(stringify!($name),include_str!(concat!("oracles/p2-jobs/",stringify!($name),".json")))}
    )*}
}
oracle!(
    jobs,
    workflows,
    artifacts,
    leases,
    validation,
    admission,
    replay,
    measured,
    rejected,
    cancellation,
    quarantine,
    alias
);

#[test]
fn racing_reports_and_acks_publish_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let f = seed(root, include_str!("oracles/p2-jobs/jobs.json"));
    let service = ControlMethods::for_state(
        Arc::new(ReadContext {
            state_dir: root.into(),
        }),
        sources(),
    );
    for index in [3, 5] {
        let method = f["calls"][index]["method"].as_str().unwrap();
        let p = &f["calls"][index]["params"];
        let results = std::thread::scope(|s| {
            let workers: Vec<_> = (0..8)
                .map(|_| s.spawn(|| service.call(method, p).unwrap()))
                .collect();
            workers
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        if index == 3 {
            assert_eq!(
                results.iter().filter(|v| v["status"] == "settled").count(),
                1
            )
        } else {
            assert!(results.iter().all(|v| v["state"] == "delivered"))
        }
    }
    assert_eq!(
        fs::read_to_string(root.join("events.jsonl"))
            .unwrap()
            .lines()
            .count(),
        3
    );
    assert_eq!(
        fs::read_to_string(root.join("control-plane/jobs.jsonl"))
            .unwrap()
            .lines()
            .count(),
        4
    );
}

#[tokio::test]
async fn socket_control_read_after_write() {
    use cyberdeck_broker::{
        methods,
        server::{BrokerServer, MethodRegistry},
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixStream,
    };
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path();
    let jobs = seed(root, include_str!("oracles/p2-jobs/jobs.json"));
    let workflows = seed(root, include_str!("oracles/p2-jobs/workflows.json"));
    let ctx = Arc::new(ReadContext {
        state_dir: root.into(),
    });
    let mut registry = MethodRegistry::broker(None, || 0);
    methods::control::register(&mut registry, ctx.clone());
    methods::agents::register(&mut registry, ctx);
    let path = root.join("p2.sock");
    let mut server = BrokerServer::bind(&path, registry).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .serve_until(async { rx.await.unwrap() })
            .await
            .unwrap();
        server.close().await.unwrap()
    });
    let mut client = BufReader::new(UnixStream::connect(&path).await.unwrap());
    let mut call = async |method: &str, params: &Value| {
        let frame = json!({"type":"request","id":1,"method":method,"params":params});
        let line = jsjson::stringify(&frame).unwrap() + "\n";
        client.get_mut().write_all(line.as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            client.read_line(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        let frame = jsjson::parse(&response).unwrap();
        assert_eq!(frame["ok"], true, "{response}");
        frame["result"].clone()
    };
    let ack = &jobs["calls"][5]["params"];
    let empty = json!({});
    assert_eq!(call("job.reportBacks", &empty).await, json!([]));
    assert_eq!(
        call("job.report", &jobs["calls"][3]["params"]).await["status"],
        "settled"
    );
    assert_eq!(call("job.get", ack).await["reportBack"]["state"], "pending");
    call("job.acknowledgeReport", ack).await;
    assert_eq!(
        call("job.reportBacks", &empty).await[0]["state"],
        "delivered"
    );
    assert_eq!(
        call("workflow.list", &empty)
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let create = &workflows["calls"][0]["params"];
    let run = call("agent.workflow.create", create).await;
    let cancel = json!({"actorSessionId":create["actorSessionId"],"runId":run["id"]});
    call("agent.workflow.cancel", &cancel).await;
    assert_eq!(
        call("workflow.list", &empty).await[1]["status"],
        "cancelled"
    );
    assert_eq!(
        call("workflow.cancel", &cancel).await["cancelledReason"],
        "cancelled by operator"
    );
    tx.send(cyberdeck_broker::server::ShutdownReason::Request)
        .unwrap();
    task.await.unwrap();
}
