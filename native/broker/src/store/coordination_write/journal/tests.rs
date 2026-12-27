mod publication_drift;

use super::*;
use crate::{projection::context::ReadContext, store::WorkerCoordinationStore};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::Barrier,
};
use uuid::Uuid;

const WHEN: &str = "2026-12-15T00:00:00.000Z";
const COMPACT: &[u8] = include_bytes!("../../../../tests/oracles/p2-coord/checkpoint.jsonl");
const CRASH: &[u8] = include_bytes!("../../../../tests/oracles/p2-coord/checkpoint-repair.jsonl");

fn id(n: usize) -> String {
    format!("10000000-0000-4000-8000-{n:012}")
}

fn envelope(n: usize) -> Value {
    // Deliberately shuffled, sparse, and with an unknown field.
    json!({"persistedAt":WHEN, "schemaVersion":1, "extra":true,
        "recordType":"worker-coordination.transaction", "transactionId":id(n)})
}

fn shared(root: &Path) -> Arc<Shared> {
    Shared::new(Arc::new(ReadContext {
        state_dir: root.to_owned(),
    }))
}

fn code(error: Error) -> &'static str {
    match error {
        Error::Store(error) => error.code(),
        Error::Refused(_) => "INVALID_REQUEST",
    }
}

#[test]
fn crash_before_sync_ignores_suffix_and_repairs_only_before_valid_append() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shared = shared(root);
    let path = WorkerCoordinationStore::new(root).path;
    let writer = Writer::default();
    writer
        .locked(root, &shared, |j| j.append(envelope(1)))
        .unwrap();
    assert_eq!(shared.generation(Cache::Replay), 1);

    // Interrupted append: no LF and no sync, including a partial UTF-8 scalar.
    files::open_private_append_file(&path)
        .unwrap()
        .write_all(b"{\"schemaVersion\":1,\"x\":\"\xf0\x90")
        .unwrap();
    let damaged = fs::read(&path).unwrap();
    let inode = fs::metadata(&path).unwrap().ino();
    WorkerCoordinationStore::new(root).load().unwrap();
    let writer = Writer::default();
    writer
        .locked(root, &shared, |j| {
            assert_eq!(j.current.lines, 1);
            Ok(())
        })
        .unwrap();
    let duplicate = writer
        .locked(root, &shared, |j| j.append(envelope(1)))
        .unwrap_err();
    assert_eq!(code(duplicate), "DUPLICATE_TRANSACTION_ID");
    let invalid = writer
        .locked(root, &shared, |j| j.append(json!({})))
        .unwrap_err();
    assert_eq!(code(invalid), "INVALID_REQUEST");
    assert_eq!(fs::read(&path).unwrap(), damaged);
    assert_eq!(shared.generation(Cache::Replay), 1);
    writer
        .locked(root, &shared, |j| j.append(envelope(2)))
        .unwrap();
    assert_ne!(fs::metadata(&path).unwrap().ino(), inode);
    assert_eq!(fs::read(&path).unwrap(), CRASH);
    assert_eq!(shared.generation(Cache::Replay), 2);
}

#[test]
fn private_mode_repair_is_selected_before_append() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shared = shared(root);
    let path = WorkerCoordinationStore::new(root).path;
    let writer = Writer::default();
    writer
        .locked(root, &shared, |j| j.append(envelope(1)))
        .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    writer.locked(root, &shared, |_| Ok(())).unwrap();
    assert_eq!(mode(&path), 0o644);
    writer
        .locked(root, &shared, |j| j.append(envelope(2)))
        .unwrap();
    assert_eq!(mode(&path), 0o600);
    assert_eq!(fs::read(path).unwrap(), CRASH);
}

#[test]
fn validates_own_batches_external_edits_and_retries_after_failure() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shared = shared(root);
    let path = WorkerCoordinationStore::new(root).path;
    let writer = Writer::default();
    writer
        .locked(root, &shared, |j| j.append(envelope(1)))
        .unwrap();
    writer
        .locked(root, &shared, |j| {
            j.append(envelope(2))?;
            j.append(envelope(3))
        })
        .unwrap();
    let complete = fs::read(&path).unwrap();
    writer
        .locked(root, &shared, |j| {
            assert_eq!(j.current.lines, 3);
            Ok(())
        })
        .unwrap();
    // Same inode, same length, changed bytes.
    let duplicate = String::from_utf8(complete.clone())
        .unwrap()
        .replace(&id(2), &id(1));
    fs::write(&path, &duplicate).unwrap();
    let failure = writer
        .locked(root, &shared, |j| j.append(envelope(4)))
        .unwrap_err();
    assert!(failure.to_string().ends_with("at line 2"));
    assert_eq!(code(failure), "DUPLICATE_TRANSACTION_ID");
    assert_eq!(fs::read_to_string(&path).unwrap(), duplicate);
    fs::write(&path, &complete).unwrap();
    writer
        .locked(root, &shared, |j| {
            assert!(j.can_continue());
            fs::write(&path, &duplicate).unwrap();
            assert!(!j.can_continue(), "same-size overwrite must end a batch");
            Ok(())
        })
        .unwrap();
    let failure = writer
        .locked(root, &shared, |j| j.append(envelope(4)))
        .unwrap_err();
    assert_eq!(code(failure), "DUPLICATE_TRANSACTION_ID");
    fs::write(&path, &complete).unwrap();
    let conflict = writer
        .locked(root, &shared, |j| {
            fs::write(&path, b"{}\n").unwrap();
            assert!(!j.can_continue());
            j.append(envelope(4))
        })
        .unwrap_err();
    assert_eq!(code(conflict), "JOURNAL_CHANGED");
    assert_eq!(fs::read(&path).unwrap(), b"{}\n");
    fs::write(&path, &complete).unwrap();
    writer
        .locked(root, &shared, |j| j.append(envelope(4)))
        .unwrap();
    let invalid = writer
        .locked(root, &shared, |j| {
            let mut row = envelope(5);
            row["receipts"] = json!([{"mutationId":"m","operation":"adopt","recordedAt":WHEN,
            "result":[{"schemaVersion":2}]}]);
            j.append(row)
        })
        .unwrap_err();
    assert_eq!(code(invalid), "SCHEMA_VERSION_UNSUPPORTED");
    assert_eq!(shared.generation(Cache::Replay), 4);
}

#[test]
fn independent_writers_serialize_selection_and_append() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shared = shared(root);
    let start = Barrier::new(2);
    std::thread::scope(|s| {
        let attempt = || {
            let writer = Writer::default();
            start.wait();
            writer
                .locked(root, &shared, |j| {
                    if j.current.lines != 0 {
                        return Ok(false);
                    }
                    j.append(envelope(1))?;
                    Ok(true)
                })
                .unwrap()
        };
        let a = s.spawn(attempt);
        let b = s.spawn(attempt);
        assert_ne!(a.join().unwrap(), b.join().unwrap());
    });
    let path = WorkerCoordinationStore::new(root).path;
    assert_eq!(fs::read_to_string(path).unwrap().lines().count(), 1);
    assert_eq!(shared.generation(Cache::Replay), 1);
}

fn large_fixture(path: &Path) {
    // Build the same >64 MiB seed as checkpoint.ts. Nothing large is stored
    // in the repository. The archive hash checks every source byte.
    let raw = include_bytes!(
        "../../../../tests/fixtures/store/ts/orchestration/worker-coordination-v1.jsonl"
    );
    let line = raw.split(|b| *b == b'\n').nth(1).unwrap();
    let mut row = jsjson::document(std::str::from_utf8(line).unwrap()).unwrap();
    let mut output = files::open_private_append_file(path).unwrap();
    row["transactionId"] = id(1).into();
    let mut first = Document(jsjson::clone_value(&row));
    first["handoffs"][0]["directive"] =
        jsjson::parse(&format!(r#""{}\ud800""#, "🙂".repeat(1025))).unwrap();
    first["events"][0]["summary"] = "🙂".repeat(513).into();
    output.write_all(&wire::line(&first).unwrap()).unwrap();

    let mut events = row["events"][0].clone();
    events["structuredFacts"] = json!({});
    for i in 0..16 {
        events["structuredFacts"][format!("k{i}")] = "x".repeat(960).into();
    }
    let mut middle = Document(jsjson::clone_value(&row));
    middle["events"] = Value::Array(vec![events; 64]);
    let retained = wire::stringify(&middle).unwrap();
    jsjson::discard(middle["receipts"].take());
    middle["receipts"] = json!([]);
    middle["audits"] = json!([]);
    let regular = wire::stringify(&middle).unwrap();
    for n in 2..70 {
        let body = if n == 14 { &retained } else { &regular };
        writeln!(output, "{}", body.replacen(&id(1), &id(n), 1)).unwrap();
    }
    row["transactionId"] = id(70).into();
    row["subjects"][0]["lifecycle"] = "done".into();
    row["handoffs"][0]["directive"] = "Updated".into();
    output.write_all(&wire::line(&row).unwrap()).unwrap();
    files::sync_and_close(output).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o777
}

#[test]
fn compacts_over_64_mib_to_typescript_bytes_and_preserves_original_inode() {
    let meta = jsjson::parse(include_str!(
        "../../../../tests/oracles/p2-coord/checkpoint.json"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = WorkerCoordinationStore::new(root).path;
    let folder = path.parent().unwrap();
    large_fixture(&path);
    let before = fs::metadata(&path).unwrap();
    assert!(before.len() > 64 * 1024 * 1024);
    assert_eq!(meta["sourceBytes"], before.len());
    let writer = Writer::default();
    let shared = shared(root);
    writer
        .locked(root, &shared, |j| {
            assert_eq!(j.current.lines, 70);
            assert_eq!(j.state().subjects[0]["lifecycle"], "done");
            assert_eq!(j.state().handoffs[0]["directive"], "Updated");
            Ok(())
        })
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), COMPACT);
    assert_ne!(before.ino(), fs::metadata(&path).unwrap().ino());
    assert_eq!(meta["directoryMode"], mode(folder));
    assert_eq!(meta["fileMode"], mode(&path));
    let name = path.file_name().unwrap().to_str().unwrap();
    let lock = folder.join(format!("{name}.lock.sqlite"));
    assert_eq!(meta["lockMode"], mode(&lock));
    assert_eq!(meta["lockHex"], hex::encode(fs::read(&lock).unwrap()));
    let files: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 3);
    let archive = files
        .iter()
        .find(|p| p.extension().is_some_and(|ext| ext == "archive"))
        .unwrap();
    let uuid = archive
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix(&format!("{name}."))
        .unwrap();
    assert_eq!(Uuid::parse_str(uuid).unwrap().get_version_num(), 4);
    assert_eq!(meta["archiveMode"], mode(archive));
    assert_eq!(before.ino(), fs::metadata(archive).unwrap().ino());
    let mut reader = File::open(archive).unwrap();
    let mut hash = Sha256::new();
    let mut chunk = vec![0; 1024 * 1024];
    loop {
        let n = reader.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        hash.update(&chunk[..n]);
    }
    assert_eq!(meta["sourceSha256"], hex::encode(hash.finalize()));
    writer
        .locked(root, &shared, |j| j.append(envelope(71)))
        .unwrap();
    assert!(fs::read(path).unwrap().starts_with(COMPACT));
}

#[test]
fn threshold_doubles_and_skips_irreducible_history_or_poor_savings() {
    let dir = tempfile::tempdir().unwrap();
    let path = WorkerCoordinationStore::new(dir.path()).path;
    files::open_private_append_file(&path)
        .unwrap()
        .write_all(CRASH)
        .unwrap();
    let mut policy = checkpoint::Policy { next: 1 };
    let size = CRASH.len() as u64;
    assert!(!policy.consider(&path, size * 3 / 4));
    assert_eq!(policy.next, size * 2);
    assert!(!policy.consider(&path, 0));
    policy.next = size;
    assert!(policy.consider(&path, 0));
    assert_eq!(policy.next, size * 2);
    assert_eq!(fs::read(&path).unwrap(), CRASH);
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn sqlite_receipt_address_failure_holds_the_batch_and_registry() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    files::ensure_private_directory(root)?;
    sqlite::transition(root, "activate")?;
    let registry = shared(root);
    let mut input = envelope(1);
    input["receipts"] = json!([{"mutationId":"key","operation":"register","recordedAt":WHEN,
        "result":{"version":1}}]);
    let canonical = wire::parse("coordination", &input)?;
    registry.coordination.locked(root, &registry, |j| {
        j.append(input)?;
        let expected = wire::stringify(&canonical["receipts"][0])?;
        assert_eq!(j.receipt_bytes("key")?.unwrap(), expected);
        assert!(j.receipt_bytes("absent")?.is_none());
        assert!(j.state().receipts.is_empty());
        // Wrong in-memory address on an otherwise unchanged generation.
        j.current
            .sql_receipts
            .index(&mut Document(canonical.clone()), 1, [0; 32])?;
        assert!(j.receipt_bytes("key").is_err());
        assert!(!j.can_continue());
        assert!(j.receipt_bytes("absent").is_err());
        assert!(j.append(envelope(2)).is_err());
        Ok(())
    })?;
    assert!(
        registry
            .coordination
            .locked(root, &registry, |_| Ok(()))
            .is_err()
    );
    assert!(
        registry
            .publication
            .get()
            .unwrap()
            .check_cache(&registry)
            .is_err()
    );
    drop(registry);
    let restarted = shared(root);
    restarted.coordination.startup(&restarted)?;
    restarted.coordination.locked(root, &restarted, |j| {
        assert_eq!(j.current.lines, 1);
        assert_eq!(
            j.receipt_bytes("key")?.unwrap(),
            wire::stringify(&canonical["receipts"][0])?
        );
        j.append(envelope(2))
    })?;
    Ok(())
}
