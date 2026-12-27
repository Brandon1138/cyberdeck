//! Exercise the public hooks in broker startup order, without a transport.
use cyberdeck_broker::{
    jsjson,
    methods::leases::{run_startup_liveness, run_startup_migration},
    store::{WorkerCoordinationStore, files},
};
use serde_json::json;
use std::fs;

#[test]
fn startup_replays_migration_and_liveness_before_serving_requests() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = WorkerCoordinationStore::new(root);
    let bindings = root.join("orchestration/bindings.jsonl");
    files::ensure_private_directory(bindings.parent().unwrap()).unwrap();
    fs::write(&bindings, include_bytes!("oracles/p2-coord/bindings.jsonl")).unwrap();
    let data = jsjson::document(include_str!("oracles/p2-coord/cases.json")).unwrap();
    let sessions = data["sessions"].as_array().unwrap();
    let mut child = sessions
        .iter()
        .find(|r| r.get("parentSessionId").is_some())
        .unwrap()
        .clone();
    let peer = &sessions[1];
    child["parentSessionId"] = peer["id"].clone();
    let input = vec![peer.clone(), child.clone()];
    let migration = run_startup_migration(root, &input).unwrap();
    assert_eq!(
        migration,
        json!({"migrated":1,"alreadyMigrated":0,"orphaned":0})
    );
    let state = store.replay_copy().unwrap();
    assert_eq!(state.receipts.len(), 1);
    let owner = &state.subjects[0]["lease"]["controller"];
    assert_eq!(
        owner["controllerId"],
        format!(
            "orchestrator:{}",
            data["bindings"][1]["key"].as_str().unwrap()
        )
    );
    assert_eq!(owner["familyId"], "orchestrator:fleet");
    assert_eq!(state.subjects[0]["origin"]["creatorSessionId"], peer["id"]);
    assert_eq!(
        state.subjects[0]["origin"]["creatorControllerId"],
        owner["controllerId"]
    );
    assert_eq!(
        state.audits[0]["actor"]["controllerId"],
        "cyberdeck-migration"
    );
    assert_eq!(
        state.receipts[0]["mutationId"],
        format!("0001-worker-coordination:{}", child["id"].as_str().unwrap())
    );
    run_startup_liveness(root, &[]).unwrap();
    let before = fs::read(&store.path).unwrap();
    let state = store.replay_copy().unwrap();
    assert_eq!(state.liveness.len(), 2);
    assert!(
        state
            .liveness
            .iter()
            .all(|l| l["state"] == "disconnected" && l["session"]["generation"] == 1)
    );
    assert_eq!(state.receipts.len(), 3);
    assert_eq!(
        run_startup_migration(root, &input).unwrap()["alreadyMigrated"],
        1
    );
    run_startup_liveness(root, &[]).unwrap();
    assert_eq!(fs::read(&store.path).unwrap(), before);
}

#[test]
fn controller_scope_does_not_come_from_an_unbound_parent() {
    let dir = tempfile::tempdir().unwrap();
    let data = jsjson::document(include_str!("oracles/p2-coord/cases.json")).unwrap();
    let child = data["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r.get("parentSessionId").is_some())
        .unwrap();
    let report = run_startup_migration(dir.path(), std::slice::from_ref(child)).unwrap();
    assert_eq!(report["orphaned"], 1);
    let state = WorkerCoordinationStore::new(dir.path())
        .replay_copy()
        .unwrap();
    assert_eq!(
        state.subjects[0]["origin"]["creatorControllerId"],
        "legacy-unresolved"
    );
    assert!(state.subjects[0]["lease"].get("controller").is_none());
    assert!(state.subjects[0]["lease"].get("tokenHash").is_none());
}

#[test]
fn writable_startup_observes_recovered_exit_once_and_keeps_migration_input() {
    writable_startup(false);
}

#[test]
fn sqlite_startup_observes_recovered_exit_once_and_keeps_migration_input() {
    writable_startup(true);
}

fn writable_startup(sqlite: bool) {
    use cyberdeck_broker::lifecycle::maintain_coordination;
    use cyberdeck_broker::{lifecycle::Startup, paths::AppPaths, store::SessionStore};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let paths = AppPaths {
        app_state_directory: root.into(),
        broker_socket_path: root.join("unused.sock"),
    };
    let bindings = root.join("orchestration/bindings.jsonl");
    files::ensure_private_directory(bindings.parent().unwrap()).unwrap();
    fs::write(&bindings, include_bytes!("oracles/p2-coord/bindings.jsonl")).unwrap();
    let data = jsjson::document(include_str!("oracles/p2-coord/cases.json")).unwrap();
    let actor = &data["sessions"][0];
    let child = &data["sessions"][4];
    assert_eq!(child["parentSessionId"], actor["id"]);
    let mut catalog = SessionStore::new(root);
    for record in [actor, child] {
        assert!(record["exitCode"].is_null());
        catalog.put(record).unwrap();
    }
    let store = WorkerCoordinationStore::new(root);
    drop(Startup::shadow(paths.clone()).unwrap());
    assert!(!store.path.exists());
    if sqlite {
        files::ensure_private_directory(root).unwrap();
        maintain_coordination(root, "activate").unwrap();
    }
    drop(Startup::recover(paths.clone()).unwrap());
    let state = store.replay_copy().unwrap();
    assert_eq!(state.subjects.len(), 1);
    assert_eq!(state.subjects[0]["lifecycle"], "working");
    let observation = state
        .liveness
        .iter()
        .find(|r| r["session"]["sessionId"] == actor["id"])
        .unwrap();
    assert_eq!(observation["state"], "disconnected");
    let history = if sqlite {
        store.path.join("store.sqlite")
    } else {
        store.path.clone()
    };
    let bytes = fs::read(&history).unwrap();
    drop(Startup::recover(paths).unwrap());
    assert_eq!(fs::read(&history).unwrap(), bytes);
    if sqlite {
        maintain_coordination(root, "downgrade").unwrap();
        assert_eq!(
            serde_json::to_value(store.load().unwrap()).unwrap(),
            serde_json::to_value(state).unwrap()
        );
    }
}
