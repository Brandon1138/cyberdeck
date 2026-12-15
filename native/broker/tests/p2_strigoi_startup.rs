//! Exercise real writable recovery without listen or provider effects.
use cyberdeck_broker::{jsjson, lifecycle::Startup, paths::AppPaths, store::strigoi::StrigoiStore};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn startup_matches_ts_resident_renewal_and_reserved_parity_seeds() {
    // Both adoption and frozen start from the resident seed.
    for seed in ["resident", "renewal", "reserved"] {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("state");
        let ts = Command::new("node")
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .env("XDG_STATE_HOME", home.path())
            .env("TSX_DISABLE_CACHE", "1")
            .args([
                "--import",
                "tsx",
                "native/broker/tests/oracles/p2-strigoi/startup.ts",
                seed,
            ])
            .arg(&root)
            .output()
            .unwrap();
        assert!(
            ts.status.success(),
            "{seed}: {}",
            String::from_utf8_lossy(&ts.stderr)
        );
        let expected = jsjson::parse(std::str::from_utf8(&ts.stdout).unwrap()).unwrap();
        let dir = root.join("orchestration/strigoi");
        let before = fs::read(dir.join("records.jsonl")).unwrap();
        let paths = AppPaths {
            app_state_directory: root.clone(),
            broker_socket_path: home.path().join("unused.sock"),
        };
        let _startup = Startup::recover(paths).unwrap();
        let store = StrigoiStore::new(&root);
        assert!(!store.held(), "{seed}");
        assert_eq!(fs::read(dir.join("records.jsonl")).unwrap(), before);
        let mut modes = json!({});
        for entry in fs::read_dir(dir).unwrap() {
            let file = entry.unwrap();
            modes[file.file_name().to_str().unwrap()] =
                json!(file.metadata().unwrap().permissions().mode() & 0o777);
        }
        assert_eq!(modes, expected["modes"], "{seed}");
        let mut sources = store.sources().unwrap();
        store.verify(&sources).unwrap();
        for row in &mut sources {
            // Generated artifact UUIDs differ. Retain the source identity,
            // content hashes, part numbers, coverage and ordering.
            row.as_object_mut().unwrap().shift_remove("copy");
        }
        assert_eq!(Value::Array(sources), expected["sources"], "{seed}");
    }
}
