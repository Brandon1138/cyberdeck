//! TS broker handler + manager + store goldens. Each case seeds an isolated
//! tree and checks every reply, relative path, file byte and permission bit.
use cyberdeck_broker::{
    jsjson,
    methods::orchestrators::{LaunchInstructions, Orchestrators, Runtime},
    projection::context::ReadContext,
    protocol::{MethodResult, RpcError},
    store::OrchestratorStore,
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

const SCENARIOS: &str = include_str!("oracles/p2-orch/expected.jsonl");

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}
fn seed(root: &Path, entries: &Value) {
    for entry in entries.as_array().unwrap() {
        let path = root.join(text(&entry["path"]));
        if let Some(body) = entry["body"].as_str() {
            fs::write(&path, body).unwrap();
        } else {
            fs::create_dir(&path).unwrap();
        }
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(entry["mode"].as_u64().unwrap() as u32),
        )
        .unwrap();
    }
}

fn tree(root: &Path, dir: &Path, rows: &mut Vec<Value>) {
    let mut paths = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect::<Vec<_>>();
    paths.sort();
    for file in paths {
        let info = fs::symlink_metadata(&file).unwrap();
        let path = file.strip_prefix(root).unwrap().to_str().unwrap();
        let mode = info.permissions().mode() & 0o7777;
        if info.is_dir() {
            rows.push(json!({"path":path,"mode":mode}));
            tree(root, &file, rows);
        } else {
            assert!(info.is_file());
            rows.push(json!({"path":path,"mode":mode,"body":fs::read_to_string(file).unwrap()}));
        }
    }
}

struct Unavailable;
impl Runtime for Unavailable {
    fn session(&self, _: &str) -> Result<Option<Arc<Value>>, RpcError> {
        Ok(None)
    }
}

struct Registry<'a> {
    ctx: Arc<ReadContext>,
    case: &'a Value,
    serial: &'a AtomicUsize,
}
impl LaunchInstructions for Registry<'_> {
    fn prepare_launch(
        &self,
        actor: &str,
        target: &Value,
        message: &str,
        id: &str,
        native: bool,
    ) -> Result<(), RpcError> {
        assert_eq!(actor, self.case["sessions"][0]["id"]);
        assert_eq!(target["id"], self.case["child"]);
        assert_eq!(message, "first turn");
        let mut store = OrchestratorStore::new(&self.ctx.state_dir);
        let activated = store
            .find_by_session_id(text(&target["id"]))
            .unwrap()
            .unwrap();
        assert_eq!(native, activated["provider"] != "cursor");
        assert_eq!(activated["initialInstructionId"], id);
        Ok(())
    }
    fn flush(&self, _: &str) -> Result<(), RpcError> {
        Err(RpcError::new("INTERNAL_ERROR", "offline"))
    }
    fn receipt(&self, target: &str, id: &str) -> Result<Option<Value>, RpcError> {
        let mut row = json!({"status":"accepted","id":id,"targetSessionId":target});
        if matches!(
            self.case["name"].as_str(),
            Some("brief-native" | "receipt-refresh")
        ) {
            row["expectedTurn"] = 1.into();
        }
        if self.case["name"] == "receipt-refresh" {
            let path = self.ctx.state_dir.join("events.jsonl");
            if fs::read_to_string(path).unwrap().lines().count() > 1 {
                row["status"] = "rendered".into();
            }
        }
        Ok(Some(row))
    }
}
impl Runtime for Registry<'_> {
    fn resident_frozen(&self, actor: &str, incarnation: u64, generation: u64) -> bool {
        self.case["frozen"] == true
            && self.case["sessions"][0]["id"] == actor
            && incarnation == 1
            && generation == 1
    }
    fn instructions(&self) -> Option<&dyn LaunchInstructions> {
        if self.case["runtime"] == "queue" {
            Some(self)
        } else {
            None
        }
    }
    fn now(&self) -> String {
        text(&self.case["at"]).into()
    }
    fn uuid(&self) -> String {
        format!(
            "aaaaaaaa-aaaa-4aaa-8aaa-{:012}",
            self.serial.fetch_add(1, Ordering::SeqCst) + 1
        )
    }
    fn session(&self, id: &str) -> Result<Option<Arc<Value>>, RpcError> {
        Ok(self.case["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
            .map(Arc::new))
    }
    fn prepare(&self, request: &Value) -> MethodResult {
        assert_ne!(
            self.case["name"], "depth-overflow",
            "validation precedes prepare"
        );
        match self.case["runtime"].as_str() {
            Some("unavailable") => return Unavailable.prepare(request),
            Some("revoke" | "refresh") => {
                let other = Orchestrators::new(
                    self.ctx.clone(),
                    Registry {
                        ctx: self.ctx.clone(),
                        ..*self
                    },
                );
                let refresh = self.case["runtime"] == "refresh";
                other.call(
                    if refresh {
                        "orchestrator.fableWorkers"
                    } else {
                        "orchestrator.peerCreate"
                    },
                    &json!({"cwd":request["cwd"],"enabled":refresh}),
                )?;
            }
            _ => {}
        }
        let mut started = json!({"id":self.case["child"]});
        if let Some(name) = request.get("name") {
            started["name"] = name.clone();
        }
        Ok(started)
    }

    fn spawn(&self, session: &Value, binding: &Value) -> Result<(), RpcError> {
        // The launch callback must already observe the synced, authorized grant.
        let mut store = OrchestratorStore::new(&self.ctx.state_dir);
        assert_eq!(
            store
                .find_by_session_id(text(&session["id"]))
                .unwrap()
                .as_ref(),
            Some(binding)
        );
        if self.case["runtime"] == "rollback-error" {
            let path = self.ctx.state_dir.join("orchestration/bindings.jsonl");
            fs::rename(&path, self.ctx.state_dir.join("saved")).unwrap();
            fs::create_dir(path).unwrap();
        }
        if matches!(
            self.case["runtime"].as_str(),
            Some("spawn-error" | "rollback-error")
        ) {
            return Err(RpcError::new("EXECUTOR_UNAVAILABLE", "spawn failed"));
        }
        Ok(())
    }
}

fn scenario(case: &Value) {
    let root = tempfile::tempdir().unwrap();
    seed(root.path(), &case["before"]);
    let name = text(&case["name"]);
    let serial = AtomicUsize::new(0);
    let ctx = Arc::new(ReadContext {
        state_dir: root.path().into(),
    });
    let open = || {
        Orchestrators::new(
            ctx.clone(),
            Registry {
                ctx: ctx.clone(),
                case,
                serial: &serial,
            },
        )
    };
    let mut manager = open();
    for call in case["calls"].as_array().unwrap() {
        let method = text(&call["method"]);
        if method == "restart" {
            manager = open();
            continue;
        }
        let actual = match manager.call(method, &call["params"]) {
            Ok(result) => json!({"result":result}),
            Err(e) => json!({"error":{"code":e.code,"message":e.message}}),
        };
        assert_eq!(
            jsjson::stringify(&actual)
                .unwrap()
                .replace(root.path().to_str().unwrap(), "<root>"),
            jsjson::stringify(&call["response"]).unwrap(),
            "{name} {method}"
        );
        if name == "rollback-error" && actual["result"].get("retrieval").is_none() {
            let path = root.path().join("orchestration/bindings.jsonl");
            fs::remove_dir(&path).unwrap();
            fs::rename(root.path().join("saved"), path).unwrap();
        }
    }
    let mut actual = vec![];
    tree(root.path(), root.path(), &mut actual);
    let expected = case["after"].as_array().unwrap();
    assert_eq!(actual.len(), expected.len(), "{name}");
    for (got, want) in actual.iter().zip(expected) {
        let normalized = jsjson::stringify(got)
            .unwrap()
            .replace(root.path().to_str().unwrap(), "<root>");
        assert_eq!(
            normalized,
            jsjson::stringify(want).unwrap(),
            "{name}: {}",
            want["path"]
        );
    }
}

#[test]
fn ts_handler_oracles() {
    for line in SCENARIOS.lines() {
        scenario(&jsjson::document(line).unwrap());
    }
}

#[test]
fn one_launch_for_concurrent_mutation_retries() {
    let case = SCENARIOS
        .lines()
        .map(|l| jsjson::parse(l).unwrap())
        .find(|s| s["name"] == "accept-retry-restart")
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    seed(tmp.path(), &case["before"]);
    let ctx = Arc::new(ReadContext {
        state_dir: tmp.path().into(),
    });
    let serial = AtomicUsize::new(0);
    let registry = Registry {
        ctx: ctx.clone(),
        case: &case,
        serial: &serial,
    };
    let model = Orchestrators::new(ctx, registry);
    let calls = &case["calls"];
    std::thread::scope(|scope| {
        let run = || {
            model
                .call("agent.orchestrator.create", &calls[0]["params"])
                .unwrap()
        };
        let threads: Vec<_> = (0..8).map(|_| scope.spawn(run)).collect();
        let created = threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(|v| v.get("retrieval").is_none())
            .count();
        assert_eq!(created, 1);
    });
    let mut actual = vec![];
    tree(tmp.path(), tmp.path(), &mut actual);
    assert_eq!(Value::Array(actual), case["after"]);
}

#[test]
fn resident_cannot_be_overwritten_or_reset_as_ordinary() {
    let case = SCENARIOS
        .lines()
        .map(|l| jsjson::parse(l).unwrap())
        .find(|s| s["name"] == "resident")
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    seed(tmp.path(), &case["before"]);
    let mut store = OrchestratorStore::new(tmp.path());
    let resident = store.get("resident:strigoi").unwrap().unwrap();
    assert_eq!(
        store.put(&resident).unwrap_err().to_string(),
        "Resident binding requires Strigoi CAS"
    );
    assert!(store.reset("resident:strigoi", text(&case["at"])).is_err());
    let mut ordinary = resident;
    ordinary.as_object_mut().unwrap().shift_remove("resident");
    ordinary["kind"] = "primary".into();
    ordinary["key"] = "fleet".into();
    assert_eq!(
        store.put(&ordinary).unwrap_err().code(),
        "STRIGOI_SESSION_CONFLICT"
    );
    let mut actual = vec![];
    tree(tmp.path(), tmp.path(), &mut actual);
    assert_eq!(Value::Array(actual), case["before"]);
}

#[test]
fn oldest_failed_mutation_replays_after_spill_without_audit_or_launch() {
    let case = SCENARIOS
        .lines()
        .map(|l| jsjson::parse(l).unwrap())
        .find(|s| s["name"] == "accept-retry-restart")
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    seed(tmp.path(), &case["before"]);
    let ctx = Arc::new(ReadContext {
        state_dir: tmp.path().into(),
    });
    let serial = AtomicUsize::new(0);
    let manager = Orchestrators::new(
        ctx.clone(),
        Registry {
            ctx,
            case: &case,
            serial: &serial,
        },
    );
    let create = "agent.orchestrator.create";
    let original = &case["calls"][0]["params"];
    let mut request = original.clone();
    request["model"] = "x".repeat(4096).into();
    let mut expected = manager.call(create, &request).unwrap();
    assert_eq!(expected["outcome"], "SELECTION_UNSUPPORTED");
    expected["retrieval"] = "replay".into();
    // Several MiB of unique refusals exceed the entire SQLite page cache.
    for index in 0..1024 {
        request["mutationId"] = format!("other-{index}").into();
        assert_eq!(
            manager.call(create, &request).unwrap()["outcome"],
            "SELECTION_UNSUPPORTED"
        );
    }
    let audit = tmp.path().join("events.jsonl");
    let before = fs::metadata(&audit).unwrap().len();
    // The retry would be launchable if the original result had been evicted.
    assert_eq!(manager.call(create, original).unwrap(), expected);
    assert_eq!(fs::metadata(audit).unwrap().len(), before);
    assert_eq!(
        fs::read_to_string(tmp.path().join("orchestration/bindings.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
}
