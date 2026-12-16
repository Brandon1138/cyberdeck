use super::*;
use crate::providers::codex_adapter::{CodexProviderAdapter, RemoteLauncher};

fn expected() -> Value {
    parse(include_str!(
        "../../../../tests/oracles/fix-core/expected.json"
    ))
    .unwrap()
}

fn adapter(root: &Path) -> ContainerProviderAdapter {
    let host = CodexProviderAdapter {
        source: Default::default(),
        home: root.into(),
        sessions_directory: None,
        conversations_directory: None,
        native_session_id: Some(BROKER.into()),
        mcp: None,
        runner: Arc::new(Git::default()),
        remote: RemoteLauncher {
            path: "/unused".into(),
            node_path: "node".into(),
            tsx: None,
        },
        orchestrator_home: None,
        workspace_trust: None,
        read_instructions: Arc::new(|_, _| Ok(None)),
    };
    ContainerProviderAdapter {
        host: Arc::new(host),
        root: root.into(),
        container_isolation: true,
        runner: Arc::new(Git::default()),
    }
}

#[test]
fn configured_host_preserves_codex_draft_and_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let adapter = adapter(tmp.path());
    for (i, case) in expected()["drafts"].as_array().unwrap().iter().enumerate() {
        let mut draft = case["draft"].clone();
        draft
            .as_object_mut()
            .unwrap()
            .shift_remove("codexActorMarker");
        let mut direct = draft.clone();
        let host = adapter
            .host
            .build_draft(&mut direct, Some("hello"), i == 1)
            .unwrap();
        let plan = adapter
            .build_draft(&mut draft, Some("hello"), i == 1)
            .unwrap();
        assert_eq!(json!(plan.launch.args), case["args"]);
        assert_eq!(host.launch.args, plan.launch.args);
        assert_eq!(direct, case["draft"]);
        assert_eq!(draft, direct);
    }
}

#[test]
fn configured_guest_workspace_failure_is_plain() {
    let tmp = tempfile::tempdir().unwrap();
    let adapter = adapter(tmp.path());
    let mut guest =
        json!({"id":ID,"executor":CONTAINER,"workspace":{"provisioning":"worker-provisioned"}});
    let error = adapter.build_draft(&mut guest, None, false).err().unwrap();
    assert_eq!(
        json!({"code":error.code,"message":error.message}),
        expected()["errors"]["workspace"]
    );
}

struct AlreadyExited(Arc<Process>);
impl SessionRuntimeAdapter for AlreadyExited {
    fn create<'a>(&'a self, _: &'a ProviderLaunchSpec, _: usize) -> Task<'a, RuntimeHandle> {
        Box::pin(async move { Ok(self.0.clone() as RuntimeHandle) })
    }
}
#[tokio::test]
async fn late_exit_before_host_cleanup_stops_only_its_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let process = Arc::new(Process::default());
    let store = ExecutionStore::open(tmp.path().into(), Default::default(), None)
        .await
        .unwrap();
    let host = Arc::new(HostExecutor::new(Arc::new(AlreadyExited(process.clone()))));
    let mut assembly = SessionRuntimeAssembly::host(LiveRegistry::new(Arc::new(Effects), 1024, 60));
    assembly.executions = Some(Arc::new(ExecutionCoordinator::new(
        store.clone(),
        host.clone(),
        None,
        None,
        json!({}),
        60000,
    )));
    let mut draft = json!({"id":ID,"provider":"codex","executor":"host","generation":1,"cwd":"/source","kind":"worker"});
    let _first = assembly
        .spawn_prepared_launch(&Provider("codex"), &mut draft, LaunchPlan::default(), &())
        .await
        .unwrap();
    // Model two queued onExit callbacks on a process that exited before
    // either subscription. Hold the host callback until inspection completes.
    let sinks = process
        .listeners
        .lock()
        .values()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(sinks.len(), 2);
    let exit = RuntimeEvent::Exit(ProcessExit {
        exit_code: 0,
        signal: None,
    });
    sinks[1](exit.clone());
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.get(ID).unwrap()["phase"] != "stopped" {
            tokio::task::yield_now().await
        }
    })
    .await
    .expect("late observer left generation one running");
    assert_eq!(store.get(ID).unwrap()["ref"]["generation"], 1);
    draft["generation"] = 2.into();
    let _second = assembly
        .spawn_prepared_launch(&Provider("codex"), &mut draft, LaunchPlan::default(), &())
        .await
        .unwrap();
    sinks[0](exit.clone());
    sinks[1](exit);
    tokio::task::yield_now().await;
    assert_eq!(
        host.inspect(draft["execution"].clone()).await.unwrap()["state"],
        "running"
    );
    assert_eq!(store.get(ID).unwrap()["phase"], "running");
    assert_eq!(store.get(ID).unwrap()["ref"]["generation"], 2);
}
