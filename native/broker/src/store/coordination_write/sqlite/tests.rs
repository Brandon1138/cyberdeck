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
