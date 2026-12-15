use super::*;
use crate::{
    paths::AppPaths,
    projection::context::ReadContext,
    protocol::{JsonlDecoder, ServerFrame},
    server::{Connection, MethodRegistry},
    store::OrchestratorStore,
};
use std::sync::Arc;

const ID: &str = "10000000-0000-4000-8000-000000000001";
fn seed(root: &Path) -> Value {
    let source = jsjson::parse(include_str!(
        "../../../../tests/oracles/p2-fleet/edits.json"
    ))
    .unwrap();
    let mut row = jsjson::parse(
        source["before"][1]["body"]
            .as_str()
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap()["snapshot"]
        .take();
    row["meaningfulUpdatedAt"] = "2001-01-01T00:00:00.000Z".into();
    row["pinned"] = true.into();
    SessionStore::new(root).put(&row).unwrap();
    row
}

async fn rpc(methods: &MethodRegistry, method: &str) -> MethodResult {
    let (connection, _rx) = Connection::new();
    let body = json!({"type":"request","id":1,"method":method,"params":{"sessionId":ID}});
    let frame = JsonlDecoder::parse(jsjson::stringify(&body).unwrap().as_bytes()).unwrap();
    let ServerFrame::Response { outcome, .. } = methods.dispatch(&connection, frame).await else {
        panic!("missing reply")
    };
    outcome
}

#[tokio::test]
async fn writable_registry_retries_after_cleanup_and_failed_catalog_commit() {
    struct Interrupt<'a>(&'a Path);
    impl RetirementRuntime for Interrupt<'_> {
        fn retire(&self, _: &Value) -> std::result::Result<(), RpcError> {
            unreachable!()
        }
        fn cleanup_launch(&self, _: &Value) -> Result<()> {
            assert!(!OrchestratorStore::binding_authority_held(self.0)?);
            let e = StrigoiStore::new(self.0);
            assert_eq!(e.evidence_safety()?["deletions"][0]["phase"], "pending");
            assert!(e.assert_retainable(&[ID.to_owned()]).is_err());
            let catalog = self.0.join("sessions/catalog.jsonl");
            fs::rename(&catalog, self.0.join("saved"))?;
            fs::create_dir(catalog)?;
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let row = seed(root);
    let paths = AppPaths {
        app_state_directory: root.to_owned(),
        broker_socket_path: root.join("unused.sock"),
    };
    let context = Arc::new(ReadContext {
        state_dir: root.to_owned(),
    });
    let model = Model::writable(Arc::new(Sessions::open_writable(context).unwrap()));
    let mut store = SessionStore::new(root);
    store.load().unwrap();
    assert!(delete_with_runtime(&model, &mut store, &row, &Interrupt(root)).is_err());
    let transcript = fs::read_to_string(root.join("threads/semantic-transcript.jsonl")).unwrap();
    assert!(transcript.contains("turn ledger retired"));
    let catalog = root.join("sessions/catalog.jsonl");
    fs::remove_dir(&catalog).unwrap();
    fs::rename(root.join("saved"), &catalog).unwrap();
    drop(model);
    let evidence = StrigoiStore::new(root);
    let startup = evidence.startup_evidence(controller_id);
    assert!(startup.interrupted.contains(ID));
    assert!(startup.protected_session_ids.contains(ID));
    assert_eq!(
        evidence.evidence_safety().unwrap()["deletions"][0]["phase"],
        "pending"
    );
    let shadow = MethodRegistry::for_state_mode(&paths, None, false).unwrap();
    assert_eq!(
        rpc(&shadow, "session.delete").await.unwrap_err().code,
        "METHOD_NOT_FOUND"
    );
    drop(shadow);

    let registry = MethodRegistry::for_state_mode(&paths, None, true).unwrap();
    assert_eq!(
        rpc(&registry, "session.togglePin").await.unwrap()["pinned"],
        false
    );
    assert_eq!(
        rpc(&registry, "session.togglePin").await.unwrap()["pinned"],
        true
    );
    assert_eq!(
        rpc(&registry, "session.delete").await.unwrap()["deleted"],
        true
    );
    assert!(store.load().unwrap().is_empty());
    assert_eq!(
        evidence.evidence_safety().unwrap()["deletions"][0]["phase"],
        "complete"
    );
}

#[test]
fn continuity_hold_at_removal_keeps_bindings_and_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let row = seed(root);
    let evidence = StrigoiStore::new(root);
    let mut transcript = Transcript::new(root, &evidence);
    for kind in [
        "claude-conversations",
        "codex-conversations",
        "turn-ledgers",
    ] {
        let path = root.join("threads").join(kind);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(format!("{ID}.json")), "keep").unwrap();
    }
    evidence.retain(&[ID.into()]).unwrap();
    let error = cleanup(&row, &mut transcript, Some(Ok(()))).unwrap_err();
    assert_eq!(error.to_string(), "STRIGOI_EVIDENCE_REFERENCED");
    for kind in [
        "claude-conversations",
        "codex-conversations",
        "turn-ledgers",
    ] {
        assert_eq!(
            fs::read_to_string(root.join(format!("threads/{kind}/{ID}.json"))).unwrap(),
            "keep"
        );
    }
}
