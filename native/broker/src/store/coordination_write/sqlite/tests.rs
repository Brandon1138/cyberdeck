use super::*;
use crate::{
    projection::{context::ReadContext, shared::Shared},
    store::WorkerCoordinationStore,
};
use std::{fs::OpenOptions, os::unix::fs::PermissionsExt, process::Command, sync::Arc};

const HISTORY: &[u8] = include_bytes!("../../../../tests/oracles/p2-coord/checkpoint.jsonl");

fn seed() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    files::ensure_private_directory(tmp.path()).unwrap();
    let path = WorkerCoordinationStore::new(tmp.path()).path;
    files::write_atomic_private_file(&path, HISTORY).unwrap();
    (tmp, path)
}

fn registry(root: &Path) -> Arc<Shared> {
    Shared::new(Arc::new(ReadContext {
        state_dir: root.into(),
    }))
}

#[test]
fn crash_at_selector_boundaries_never_erases_the_latest_commit() {
    const NAME: &str = "store::coordination_write::sqlite::tests::crash_at_selector_boundaries_never_erases_the_latest_commit";
    if let Ok(stage) = std::env::var("CD_TEST_INTERRUPTED_SELECTOR") {
        let root = std::env::current_dir().unwrap();
        assert_eq!(fs::read_to_string(root.join("fixture")).unwrap(), stage);
        let action = if matches!(stage.as_str(), "selected" | "guard") {
            "activate"
        } else {
            "downgrade"
        };
        transition(&root, action).unwrap();
        panic!("fault not reached");
    }
    for stage in ["guard", "selected", "export", "restored"] {
        let (tmp, path) = seed();
        let root = tmp.path();
        let mut expected = HISTORY.to_vec();
        if matches!(stage, "export" | "restored") {
            transition(root, "activate").unwrap();
            let shared = registry(root);
            let input = serde_json::json!({"schemaVersion":1,"recordType":"worker-coordination.transaction",
                "transactionId":Uuid::new_v4(),"persistedAt":"2026-12-15T00:00:00.000Z"});
            expected.extend(
                crate::store::wire::line(
                    &crate::store::wire::parse("coordination", &input).unwrap(),
                )
                .unwrap(),
            );
            shared
                .coordination
                .locked(root, &shared, |j| j.append(input))
                .unwrap();
        }
        files::write_atomic_private_file(&root.join("fixture"), stage).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .current_dir(root)
            .env_clear()
            .env("CD_TEST_INTERRUPTED_SELECTOR", stage)
            .env("HOME", root)
            .args(["--exact", NAME])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(77), "{stage}");
        if matches!(stage, "guard" | "restored") {
            assert!(WorkerCoordinationStore::new(root).load().is_err());
            assert!(transition(root, "activate").is_err());
            transition(root, "recover").unwrap();
        } else {
            assert!(path.is_symlink());
            assert!(transition(root, "recover").is_err());
            transition(root, "verify").unwrap();
            transition(root, "downgrade").unwrap();
        }
        assert_eq!(fs::read(path).unwrap(), expected);
    }
}

#[test]
fn selected_unflushed_append_recovers_only_under_ownership_and_retries_once() {
    use crate::store::wire;

    const NAME: &str = "store::coordination_write::sqlite::tests::selected_unflushed_append_recovers_only_under_ownership_and_retries_once";
    let row = |id: &str| {
        serde_json::json!({
            "schemaVersion":1, "recordType":"worker-coordination.transaction",
            "transactionId":id, "persistedAt":"2026-12-15T00:00:00.000Z",
            "receipts":[{"mutationId":id, "operation":"register",
                "recordedAt":"2026-12-15T00:00:00.000Z", "result":{"id":id}}]
        })
    };
    let append = |root: &Path, id: &str| {
        let shared = registry(root);
        shared
            .coordination
            .locked(root, &shared, |journal| journal.append(row(id)))
            .unwrap();
    };
    let own = |root: &Path| {
        files::try_acquire_file_lock(&root.join("broker.lock.sqlite"))
            .unwrap()
            .unwrap()
    };
    if let Ok(id) = std::env::var("CD_TEST_COORD_SQLITE_TRANSACTION") {
        let root = std::env::current_dir().unwrap();
        assert_eq!(fs::read_to_string(root.join("fixture")).unwrap(), id);
        let _owner = own(&root);
        prepare(&root).unwrap();
        append(&root, &id);
        panic!("missed interruption before cache flush");
    }

    for recovery in ["prepare", "verify", "downgrade"] {
        let (tmp, path) = seed();
        let root = tmp.path();
        let committed = Uuid::new_v4().to_string();
        let interrupted = Uuid::new_v4().to_string();
        transition(root, "activate").unwrap();
        let generation = path.canonicalize().unwrap();
        let db = generation.join("store.sqlite");
        let journal = generation.join("store.sqlite-journal");
        {
            let _owner = own(root);
            prepare(root).unwrap();
            append(root, &committed);
        }
        let store = WorkerCoordinationStore::new(root);
        let prior = store.load().unwrap().receipts;
        assert_eq!(prior.last().unwrap()["mutationId"], committed);
        let before = fs::read(&db).unwrap();
        files::write_atomic_private_file(&root.join("fixture"), &interrupted).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("CD_TEST_COORD_SQLITE_INTERRUPT", "unflushed")
            .env("CD_TEST_COORD_SQLITE_TRANSACTION", &interrupted)
            .args(["--exact", NAME])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(86));

        let unsealed = fs::read(&journal).unwrap();
        assert!(unsealed.len() > 512);
        assert_eq!(unsealed[..12], [0; 12]);
        let inode = journal.metadata().unwrap().ino();
        assert!(store.load().is_err());
        assert!(store.read_evidence().is_err());
        assert_eq!(fs::read(&journal).unwrap(), unsealed);
        assert_eq!(fs::read(&db).unwrap(), before);

        let check_retained = || {
            assert!(!journal.exists());
            let saved: Vec<_> = fs::read_dir(&generation)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "journal"))
                .collect();
            assert_eq!(saved.len(), 1);
            let name = saved[0].file_stem().unwrap().to_str().unwrap();
            let id = Uuid::parse_str(name.strip_prefix("unsealed-").unwrap()).unwrap();
            assert_eq!(name, format!("unsealed-{id}"));
            let metadata = saved[0].symlink_metadata().unwrap();
            private(&metadata).unwrap();
            assert_eq!(metadata.ino(), inode);
            assert_eq!(fs::read(&saved[0]).unwrap(), unsealed);
        };
        if recovery == "downgrade" {
            transition(root, recovery).unwrap();
            check_retained();
            let mut expected = HISTORY.to_vec();
            expected.extend(
                wire::line(&wire::parse("coordination", &row(&committed)).unwrap()).unwrap(),
            );
            assert_eq!(fs::read(&path).unwrap(), expected);
            assert_eq!(store.load().unwrap().receipts, prior);
            continue;
        }
        if recovery == "verify" {
            transition(root, recovery).unwrap();
        }
        {
            let _owner = own(root);
            if recovery == "prepare" {
                prepare(root).unwrap();
            }
            check_retained();
            assert_eq!(fs::read(&db).unwrap(), before);
            assert_eq!(store.load().unwrap().receipts, prior);
            append(root, &interrupted);
        }
        transition(root, "verify").unwrap();
        transition(root, "downgrade").unwrap();
        check_retained();
        let mut expected = HISTORY.to_vec();
        for id in [&committed, &interrupted] {
            expected.extend(wire::line(&wire::parse("coordination", &row(id)).unwrap()).unwrap());
        }
        assert_eq!(fs::read(path).unwrap(), expected);
        let receipts = store.load().unwrap().receipts;
        assert_eq!(receipts.len(), prior.len() + 1);
        assert_eq!(&receipts[..prior.len()], prior.as_slice());
        assert_eq!(receipts.last().unwrap()["mutationId"], interrupted);
    }
}

#[test]
fn selected_store_refuses_missing_link_replaced_generation_and_unowned_files() {
    for case in [
        "selector",
        "both",
        "target",
        "replaced",
        "permissions",
        "guard",
        "extra",
        "stale",
    ] {
        let (tmp, path) = seed();
        let root = tmp.path();
        transition(root, "activate").unwrap();
        let generation = path.canonicalize().unwrap();
        let db = generation.join("store.sqlite");
        let guard = path.with_file_name(GUARD);
        // Even a pre-guard client opening with create + append must fail.
        let old_writer = || OpenOptions::new().append(true).create(true).open(&path);
        assert!(old_writer().is_err());
        let shared = registry(root);
        shared.coordination.startup(&shared).unwrap();
        match case {
            "selector" => fs::remove_file(&path).unwrap(),
            "both" => {
                fs::remove_file(&path).unwrap();
                fs::remove_file(&guard).unwrap();
            }
            "target" => {
                fs::rename(&generation, generation.with_extension("lost")).unwrap();
                assert!(old_writer().is_err());
            }
            "replaced" => files::write_atomic_private_file(&db, fs::read(&db).unwrap()).unwrap(),
            "permissions" => {
                fs::set_permissions(&guard, fs::Permissions::from_mode(0o644)).unwrap()
            }
            "guard" => fs::remove_file(&guard).unwrap(),
            "extra" => files::write_atomic_private_file(
                &guard,
                [fs::read(&guard).unwrap(), b"extra".to_vec()].concat(),
            )
            .unwrap(),
            "stale" => {
                files::write_atomic_private_file(&path, []).unwrap();
                assert!(transition(root, "recover").is_err());
            }
            _ => unreachable!(),
        }
        assert!(
            shared
                .coordination
                .locked(root, &shared, |_| Ok(()))
                .is_err(),
            "{case}"
        );
        assert!(
            shared.publication.get().unwrap().reader(&shared).is_err(),
            "{case}"
        );
        assert!(
            WorkerCoordinationStore::new(root).read_evidence().is_err(),
            "{case}"
        );
        assert!(transition(root, "verify").is_err(), "{case}");
        assert!(transition(root, "downgrade").is_err(), "{case}");
    }
}

#[test]
fn shadow_disagreement_cannot_authorize_or_veto_a_v1_mutation() {
    let (tmp, path) = seed();
    let root = tmp.path();
    transition(root, "shadow").unwrap();
    let selection = Selection::read(&path, SHADOW).unwrap().unwrap();
    let db = selection.database(&path);
    let shared = registry(root);
    shared.coordination.startup(&shared).unwrap();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o644)).unwrap();
    let row = serde_json::json!({"schemaVersion":1,"recordType":"worker-coordination.transaction",
        "transactionId":Uuid::new_v4(),"persistedAt":"2026-12-15T00:00:00.000Z"});
    shared
        .coordination
        .locked(root, &shared, |j| j.append(row))
        .unwrap();
    assert!(fs::read(&path).unwrap().starts_with(HISTORY));
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 71);
    drop(shared);
    fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(transition(root, "verify").is_err());
    assert!(transition(root, "activate").is_err());
    transition(root, "off").unwrap();
    transition(root, "shadow").unwrap();
    transition(root, "verify").unwrap();
}

#[test]
fn another_process_cannot_promote_or_downgrade_a_running_broker() {
    const NAME: &str = "store::coordination_write::sqlite::tests::another_process_cannot_promote_or_downgrade_a_running_broker";
    if let Ok(action) = std::env::var("CD_TEST_BLOCKED_TRANSITION") {
        let root = std::env::current_dir().unwrap();
        assert_eq!(fs::read_to_string(root.join("fixture")).unwrap(), action);
        assert!(matches!(
            transition(&root, &action),
            Err(StoreError::Changed(
                "Stop the broker before coordination maintenance"
            ))
        ));
        return;
    }
    let (tmp, path) = seed();
    let root = tmp.path();
    for action in ["activate", "downgrade"] {
        let owner = files::try_acquire_file_lock(&root.join("broker.lock.sqlite"))
            .unwrap()
            .unwrap();
        files::write_atomic_private_file(&root.join("fixture"), action).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .current_dir(root)
            .env_clear()
            .env("CD_TEST_BLOCKED_TRANSITION", action)
            .args(["--exact", NAME])
            .status()
            .unwrap();
        assert!(status.success());
        drop(owner);
        transition(root, action).unwrap();
    }
    assert_eq!(fs::read(path).unwrap(), HISTORY);
}

#[test]
fn a_detached_resident_is_not_an_offline_migration_window() {
    for handoff in [
        "strigoi-maintenance/current.json",
        "strigoi-maintenance.json",
    ] {
        let (tmp, path) = seed();
        let root = tmp.path();
        let marker = root.join(handoff);
        files::write_atomic_private_file(&marker, b"pending").unwrap();
        for action in ["shadow", "activate"] {
            assert!(transition(root, action).is_err());
            assert_eq!(fs::read(&path).unwrap(), HISTORY);
        }
        fs::remove_file(&marker).unwrap();
        transition(root, "activate").unwrap();
        files::write_atomic_private_file(&marker, b"pending").unwrap();
        assert!(transition(root, "downgrade").is_err());
        assert!(path.is_symlink());
        transition(root, "verify").unwrap();
    }
}
