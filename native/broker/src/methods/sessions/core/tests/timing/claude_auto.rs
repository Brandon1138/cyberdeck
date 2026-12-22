use super::*;
use crate::providers::claude::ClaudeProviderAdapter;

const AUTO: &[u8] = "❯ \r\n────────────────\r\n⏵⏵ auto mode on (shift+tab to cycle)".as_bytes();
const PLAN: &[u8] = "❯ \r\n────────────────\r\n⏸ plan mode on (shift+tab to cycle)".as_bytes();

#[tokio::test]
async fn claude_auto_guards_start_first_prompt_and_every_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let terminal = Arc::new(Terminal::default());
    assert!(core.install_executor(Arc::new(Launch(terminal.clone()))));
    let mut adapter = ClaudeProviderAdapter::new(Default::default(), root.into(), root.into());
    adapter.launch_files = crate::providers::SessionLaunchFiles(root.join("launch"));
    core.registry().register_adapter(Arc::new(adapter));
    let start = |sandbox: &str| {
        let request = json!({"provider":"claude","model":"opus","cwd":root,"kind":"worker",
            "approvalMode":"prompt","sandbox":sandbox,"detached":true,"executor":"host"});
        core.start(request, Some("A first task".into()), None, None, None)
    };
    *terminal.frame.lock() = Bytes::from_static(PLAN);
    assert_eq!(
        start("read-only").await.unwrap_err().code,
        "PROVIDER_SANDBOX_UNSUPPORTED"
    );
    assert!(terminal.signals.lock().is_empty());
    assert_eq!(
        start("workspace-write").await.unwrap_err().code,
        "PROVIDER_PERMISSION_MODE_NOT_APPLIED"
    );
    assert_eq!(terminal.signals.lock().len(), 1);
    assert!(terminal.sink.lock().is_none());
    assert!(terminal.writes.lock().is_empty());

    *terminal.frame.lock() = Bytes::from_static(AUTO);
    let record = start("workspace-write").await.unwrap();
    let id = text(&record["id"]);
    assert_eq!(record["approvalMode"], "auto");
    assert_eq!(record["generation"], 1);
    {
        let writes = terminal.writes.lock();
        assert_eq!(writes.len(), 1);
        let message = String::from_utf8_lossy(&writes[0]);
        assert!(message.starts_with("\x1b[200~"));
        assert!(message.contains("A first task"));
        assert!(message.ends_with("\x1b[201~\x1b[13u"));
    }
    terminal.exit();
    exited(core.registry(), id).await;
    let session = core.registry().session(id).unwrap();
    session.lock().record["approvalMode"] = "prompt".into();
    session.lock().record["sandbox"] = "read-only".into();
    assert_eq!(
        core.resume(id).await.unwrap_err().code,
        "PROVIDER_SANDBOX_UNSUPPORTED"
    );
    assert_eq!(terminal.signals.lock().len(), 1);
    session.lock().record["sandbox"] = "workspace-write".into();
    *terminal.frame.lock() = Bytes::from_static(PLAN);
    assert_eq!(
        core.resume(id).await.unwrap_err().code,
        "PROVIDER_PERMISSION_MODE_NOT_APPLIED"
    );
    assert_eq!(terminal.signals.lock().len(), 2);
    assert_eq!(session.lock().record["generation"], 1);
    assert_eq!(session.lock().record["approvalMode"], "prompt");
    *terminal.frame.lock() = Bytes::from_static(AUTO);
    let resumed = core.resume(id).await.unwrap();
    assert_eq!(resumed["generation"], 2);
    assert_eq!(resumed["approvalMode"], "auto");
    assert_eq!(terminal.writes.lock().len(), 1);
    terminal.exit();
    exited(core.registry(), id).await;
    core.shutdown().await.unwrap();
}
