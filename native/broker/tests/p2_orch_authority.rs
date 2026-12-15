use cyberdeck_broker::{
    jsjson,
    methods::orchestrators::{OrchestratorControllerDirectory, Orchestrators, Runtime},
    projection::context::ReadContext,
    protocol::RpcError,
    store::{
        OrchestratorStore,
        orchestrator_grants::{
            ORCHESTRATOR_GRANT_CAPABILITIES, launch_grant, peer_grant_capabilities,
            peer_orchestrator_key,
        },
    },
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
};

const CONTROLLERS: &str = include_str!("oracles/p2-orch/controllers.jsonl");
const PEER: &str = "22222222-2222-4222-8222-222222222222";

#[test]
fn controller_and_grant_match_typescript() {
    for line in CONTROLLERS.lines() {
        let row = jsjson::document(line).unwrap();
        let b = &row["binding"];
        let caps = b["grant"]["capabilities"].as_array().unwrap();
        assert_eq!(
            peer_grant_capabilities(caps),
            *row["grant"].as_array().unwrap()
        );
        let id = b["sessionId"].as_str().unwrap();
        assert_eq!(launch_grant(id, &b["scope"], Some(caps)), b["grant"]);
        if b["kind"] != "peer" {
            assert_eq!(launch_grant(id, &b["scope"], None), b["grant"]);
            assert_eq!(json!(ORCHESTRATOR_GRANT_CAPABILITIES), row["grant"]);
        }
        assert_eq!(
            jsjson::stringify(&OrchestratorControllerDirectory::identity(b)).unwrap(),
            jsjson::stringify(&row["controller"]).unwrap()
        );
    }
}

#[test]
fn total_over_binding_kinds_and_all_grant_subsets() {
    let seeds: Vec<_> = CONTROLLERS
        .lines()
        .map(|line| jsjson::parse(line).unwrap()["binding"].clone())
        .collect();
    let mut all: Vec<_> = ORCHESTRATOR_GRANT_CAPABILITIES
        .iter()
        .map(|&s| json!(s))
        .collect();
    all.push(json!("worker.start.fable"));
    for bits in 0..(1 << all.len()) {
        let creator: Vec<_> = all
            .iter()
            .enumerate()
            .filter(|(i, _)| bits & (1 << i) != 0)
            .map(|(_, c)| c.clone())
            .collect();
        assert_eq!(peer_grant_capabilities(&creator), creator);
        for seed in &seeds {
            let mut b = seed.clone();
            b["grant"]["capabilities"] = Value::Array(creator.clone());
            let c = OrchestratorControllerDirectory::identity(&b);
            let id = c["controllerId"].as_str().unwrap();
            assert!(jsjson::utf16_len(id) <= 256);
            assert_eq!(
                id.strip_prefix("orchestrator:"),
                c["scope"]["scopeId"].as_str()
            );
            if b["kind"] == "peer" {
                assert_ne!(c["controllerId"], c["familyId"]);
            } else {
                assert_eq!(c["controllerId"], c["familyId"]);
            }
        }
    }
}

#[test]
fn directory_preserves_explicit_kind_and_resolves_legacy_rebind_order() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = OrchestratorStore::new(tmp.path());
    let mut binding =
        jsjson::parse(CONTROLLERS.lines().nth(1).unwrap()).unwrap()["binding"].clone();
    binding.as_object_mut().unwrap().shift_remove("kind");
    store.put(&binding).unwrap();
    let mut primary = binding.clone();
    primary["key"] = peer_orchestrator_key("workspace:/literal", PEER).into();
    primary["kind"] = "primary".into();
    store.put(&primary).unwrap();
    store.put(&binding).unwrap();
    let mut directory = OrchestratorControllerDirectory(&mut store);
    let list = directory.list_controllers().unwrap();
    assert_eq!(list.len(), 2);
    let peer = directory.for_session(PEER).unwrap().unwrap();
    assert_eq!(peer["familyId"], "orchestrator:fleet");
    assert_eq!(
        peer,
        directory
            .for_controller(peer["controllerId"].as_str().unwrap())
            .unwrap()
            .unwrap()
    );
    assert_eq!(
        list[1]["controller"]["controllerId"],
        list[1]["controller"]["familyId"]
    );
    store
        .reset(
            binding["key"].as_str().unwrap(),
            binding["updatedAt"].as_str().unwrap(),
        )
        .unwrap();
    assert_eq!(
        store.find_by_session_id(PEER).unwrap().unwrap()["kind"],
        "primary"
    );
}

#[test]
fn missing_state_aliases_serialize_and_allow_nested_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let alias = tmp.path().join("link");
    std::os::unix::fs::symlink(tmp.path(), &alias).unwrap();
    let roots = [
        tmp.path().join("missing/child"),
        alias.join("missing/child"),
    ];
    let barrier = Barrier::new(8);
    let active = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for i in 0..8 {
            let path = &roots[i % 2];
            let other = &roots[(i + 1) % 2];
            let (active, barrier) = (&active, &barrier);
            scope.spawn(move || {
                barrier.wait();
                assert!(!OrchestratorStore::binding_authority_held(path).unwrap());
                OrchestratorStore::with_binding_authority(path, || {
                    assert!(OrchestratorStore::binding_authority_held(other).unwrap());
                    assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0);
                    std::fs::create_dir_all(path).unwrap();
                    let mut store = OrchestratorStore::new(other);
                    store
                        .with_authority(|s| assert!(s.list().unwrap().is_empty()))
                        .unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    assert_eq!(active.fetch_sub(1, Ordering::SeqCst), 1);
                })
                .unwrap();
                assert!(!OrchestratorStore::binding_authority_held(other).unwrap());
            });
        }
    });
}

struct NoRuntime;
impl Runtime for NoRuntime {
    fn session(&self, _: &str) -> Result<Option<Arc<Value>>, RpcError> {
        Ok(None)
    }
}

#[test]
fn parallel_managers_cannot_lose_independent_grant_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = OrchestratorStore::new(tmp.path());
    let b = jsjson::parse(CONTROLLERS.lines().next().unwrap()).unwrap();
    store.put(&b["binding"]).unwrap();
    let ctx = Arc::new(ReadContext {
        state_dir: tmp.path().into(),
    });
    std::thread::scope(|scope| {
        let barrier = Arc::new(Barrier::new(2));
        for (method, enabled) in [
            ("orchestrator.fableWorkers", true),
            ("orchestrator.peerCreate", false),
        ] {
            let manager = Orchestrators::new(ctx.clone(), NoRuntime);
            let barrier = barrier.clone();
            scope.spawn(move || {
                barrier.wait();
                manager
                    .call(method, &json!({"cwd":"/","enabled":enabled}))
                    .unwrap();
            });
        }
    });
    let row = store.get("fleet").unwrap().unwrap();
    let caps = row["grant"]["capabilities"].as_array().unwrap();
    assert!(caps.iter().any(|c| c == "worker.start.fable"));
    assert!(!caps.iter().any(|c| c == "orchestrator.create"));
}
