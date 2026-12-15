use super::*;
use crate::{
    methods::sessions::{Model, handle},
    paths::AppPaths,
};

mod fixture {
    use super::{OrchestratorStore, jsjson};
    include!("../../../tests/oracles/p2-orch/fleet.rs");
}

#[test]
fn reset_refreshes_warm_ownership_and_publishes_a_removal_delta() {
    let root = tempfile::tempdir().unwrap();
    let id = fixture::seed(root.path());
    let paths = AppPaths {
        app_state_directory: root.path().into(),
        broker_socket_path: root.path().join("unused"),
    };
    let mut registry = MethodRegistry::for_state_mode(&paths, None, true).unwrap();
    let shared = registry.reads(Arc::new(ReadContext {
        state_dir: root.path().into(),
    }));
    let sessions = Arc::new(Sessions::from_shared(shared.clone()).unwrap());
    let reader = Model::writable(sessions.clone());
    let writer = Orchestrators::from_shared(shared, sessions.clone());
    let owners = || handle(&reader, "fleet.orchestratorOwnership", &json!({})).unwrap();
    assert_eq!(owners()[0]["sessionId"], id);
    let full = handle(&reader, "fleet.snapshot", &json!({})).unwrap();
    writer
        .call(
            "orchestrator.fableWorkers",
            &json!({"cwd":"/","enabled":true}),
        )
        .unwrap();
    // No intervening read to refresh the invalidated generation.
    assert_eq!(
        writer
            .call("orchestrator.reset", &json!({"cwd":"/"}))
            .unwrap()["reset"],
        true
    );
    assert_eq!(owners(), json!([]));
    let delta = handle(
        &reader,
        "fleet.snapshot",
        &json!({"version":full["version"]}),
    )
    .unwrap();
    fixture::check_delta(&full, &delta, &id);
    assert_eq!(sessions.cursor(), 0);
}

#[tokio::test]
async fn successful_matching_replies_only_signal_fleet() {
    let root = tempfile::tempdir().unwrap();
    let paths = AppPaths {
        app_state_directory: root.path().into(),
        broker_socket_path: root.path().join("unused"),
    };
    let mut registry = MethodRegistry::for_state_mode(&paths, None, true).unwrap();
    let ctx = Arc::new(ReadContext {
        state_dir: root.path().into(),
    });
    assert!(registry.reads(ctx.clone()).fleet_invalidate.get().is_some());
    // Probe the same route completion callback independently of the timer.
    let sessions = Arc::new(Sessions::open(ctx).unwrap());
    let shared = sessions.shared.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    assert!(
        shared
            .fleet_invalidate
            .set(Box::new(move || tx.send(()).unwrap()))
            .is_ok()
    );
    let model = Arc::new(Orchestrators::from_shared(shared, sessions.clone()));
    let call = |method, params: Value| {
        dispatch(
            model.clone(),
            method,
            RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
        )
    };
    let cwd = json!({"cwd":"/"});
    assert_eq!(
        call("orchestrator.reset", cwd.clone()).await.unwrap()["reset"],
        false
    );
    rx.try_recv().unwrap();
    call("orchestrator.peerCreate", cwd.clone()).await.unwrap();
    rx.try_recv().unwrap();
    let params = json!({"actorSessionId":"11111111-1111-4111-8111-111111111111",
        "provider":"claude","model":"opus","cwd":"/","reason":"test"});
    assert_eq!(
        call("agent.orchestrator.create", params).await.unwrap()["outcome"],
        "DENIED"
    );
    rx.try_recv().unwrap();
    assert!(call("orchestrator.reset", json!({})).await.is_err());
    call("orchestrator.fableWorkers", cwd).await.unwrap();
    call("orchestrator.cavemanWorkers", json!({}))
        .await
        .unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(sessions.cursor(), 0);
}
