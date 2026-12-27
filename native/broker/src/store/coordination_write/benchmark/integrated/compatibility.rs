//! Exercise actual selector transitions and the v1 reader used on downgrade.
use super::{registry, row, transition};
use crate::store::{WorkerCoordinationStore, files, wire};
use anyhow::Result;
use serde_json::Value;
use std::{env, fs, path::Path, process::Command};

fn ts(root: &Path, expected: Option<&Value>) -> Result<()> {
    if env::var("CD_BENCH_TS").as_deref() != Ok("1") {
        return Ok(());
    }
    let result = Command::new("node")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .args(["--import", "tsx", "--input-type=module", "--eval"])
        .arg(r#"
            import assert from "node:assert/strict";
            import { WorkerCoordinationStore } from "./src/persistence/worker-coordination-store.ts";
            const store = new WorkerCoordinationStore(process.argv[1]);
            if (process.argv[2] === "selected") {
                const hold = { code: "SCHEMA_VERSION_UNSUPPORTED" };
                await assert.rejects(store.load(), hold);
                await assert.rejects(store.append({}), hold);
                await assert.rejects(store.readEvidence(), hold);
            } else {
                process.stdout.write(JSON.stringify(await store.load()));
            }
        "#)
        .arg(root)
        .arg(if expected.is_some() { "jsonl" } else { "selected" })
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    if let Some(expected) = expected {
        assert_eq!(&crate::jsjson::parse_slice(&result.stdout)?, expected);
    }
    Ok(())
}

#[test]
fn legacy_round_trip() -> Result<()> {
    for source in [
        include_bytes!(
            "../../../../../tests/fixtures/store/ts/orchestration/worker-coordination-v1.jsonl"
        )
        .as_slice(),
        include_bytes!("../../../../../tests/oracles/p2-coord/checkpoint.jsonl").as_slice(),
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        files::ensure_private_directory(root)?;
        let store = WorkerCoordinationStore::new(root);
        let cut = source.iter().rposition(|b| *b == b'\n').unwrap() + 1;
        let mut expected = source[..cut].to_vec();
        let invalid = [&expected[..], b"{}\n"].concat();
        files::write_atomic_private_file(&store.path, &invalid)?;
        assert!(transition(root, "activate").is_err());
        assert_eq!(fs::read(&store.path)?, invalid);
        files::write_atomic_private_file(&store.path, source)?;
        let before = serde_json::to_value(store.load()?)?;
        transition(root, "activate")?;
        assert!(store.path.is_symlink());
        let retained = store.path.canonicalize()?.join("source.jsonl");
        assert_eq!(fs::read(&retained)?, source);
        assert_eq!(serde_json::to_value(store.load()?)?, before);
        ts(root, None)?;
        let input = row(42);
        {
            let _owner = files::try_acquire_file_lock(&root.join("broker.lock.sqlite"))?.unwrap();
            let shared = registry(root);
            let writer = &shared.coordination;
            assert!(writer.startup(&shared)?.is_some());
            writer.locked(root, &shared, |j| j.append(input.clone()))?;
            // The low-level append path must reject a duplicate transaction.
            // Mutation replay belongs to the broker methods above it.
            assert!(
                writer
                    .locked(root, &shared, |j| j.append(input.clone()))
                    .is_err()
            );
        }
        let after = serde_json::to_value(store.load()?)?;
        assert_eq!(
            after["receipts"].as_array().unwrap().len(),
            before["receipts"].as_array().unwrap().len() + 1
        );
        expected.extend(wire::line(&wire::parse("coordination", &input)?)?);
        transition(root, "downgrade")?;
        assert_eq!(fs::read(&store.path)?, expected);
        assert_eq!(serde_json::to_value(store.load()?)?, after);
        ts(root, Some(&after))?;
        transition(root, "activate")?;
        transition(root, "downgrade")?;
        assert_eq!(fs::read(&store.path)?, expected);
        assert_eq!(fs::read(&retained)?, source);
    }
    Ok(())
}
