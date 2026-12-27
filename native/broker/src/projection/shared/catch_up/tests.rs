use super::*;
use crate::store::files;
use std::{fs, os::unix::fs::PermissionsExt};

#[test]
fn bounded_suffix_rejects_overflow_and_discontinuity() {
    let mut suffix = Suffix::default();
    for generation in 0..MAX_ROWS {
        suffix.push(generation as u64, "x");
    }
    assert_eq!(suffix.rows.len(), MAX_ROWS);
    suffix.push(MAX_ROWS as u64, "x");
    assert!(suffix.rows.is_empty());
    suffix.push(0, &"x".repeat(MAX_BYTES));
    assert_eq!(suffix.bytes, MAX_BYTES);
    suffix.push(1, "x");
    assert!(suffix.rows.is_empty());
    suffix.push(3, &"x".repeat(MAX_BYTES + 1));
    assert!(suffix.rows.is_empty());
    suffix.push(4, "x");
    suffix.push(6, "x");
    assert!(suffix.rows.is_empty());
}

fn counts(h: &History) -> (usize, usize, usize) {
    h.db.query_row(
        "SELECT (SELECT count(*) FROM events),(SELECT count(*) FROM audits),
                (SELECT count(*) FROM sqlite_schema WHERE name='probe')",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

#[test]
fn sql_reader_contention_reuses_only_exact_unpinned_committed_suffix() {
    let bytes = include_bytes!(
        "../../../../tests/fixtures/store/ts/orchestration/worker-coordination-v1.jsonl"
    );
    let fixture =
        |index| std::str::from_utf8(bytes.split(|&b| b == b'\n').nth(index).unwrap()).unwrap();
    for case in [
        "catch_up",
        "gap",
        "pinned",
        "changed",
        "-journal",
        "-wal",
        "-shm",
        "uncertain",
        "reordered",
        "damaged",
        "malformed",
        "invalid_schema",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("orchestration/worker-coordination-v1.jsonl");
        files::ensure_private_directory(root).unwrap();
        files::ensure_private_directory(path.parent().unwrap()).unwrap();
        files::write_atomic_private_file(&path, format!("{}\n", fixture(0))).unwrap();
        crate::lifecycle::maintain_coordination(root, "activate").unwrap();
        let _owner = files::try_acquire_file_lock(&root.join("broker.lock.sqlite"))
            .unwrap()
            .unwrap();
        let shared = Shared::new(Arc::new(ReadContext {
            state_dir: root.to_owned(),
        }));
        let mut pin = shared.coordination.startup(&shared).unwrap();
        pin.as_ref()
            .unwrap()
            .lock()
            .db
            .execute_batch("CREATE TABLE probe(x)")
            .unwrap();
        if case != "pinned" {
            drop(pin.take());
        }
        let write = |row| shared.coordination.locked(root, &shared, |j| j.append(row));
        // with_replay releases pending but retains replay through the page.
        // A commit here deterministically loses try_lock without timing races.
        shared
            .events(|h| {
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        write(jsjson::parse(fixture(1)).unwrap()).unwrap();
                        write(jsjson::parse(fixture(2)).unwrap()).unwrap();
                    });
                });
                assert_eq!(counts(h), (0, 0, 1));
                Ok(())
            })
            .unwrap();
        assert_eq!(shared.deferred.lock().rows.len(), 2);
        match case {
            "gap" => shared.invalidate(Cache::Replay),
            "changed" => {
                fs::set_permissions(path.join("store.sqlite"), fs::Permissions::from_mode(0o640))
                    .unwrap();
            }
            "-journal" | "-wal" | "-shm" => {
                files::write_atomic_private_file(
                    &path.join(format!("store.sqlite{case}")),
                    "partial",
                )
                .unwrap();
            }
            "uncertain" => {
                *shared.publication.get().unwrap().after_sql_commit.lock() = Some(Box::new(|| {
                    Err(std::io::Error::from_raw_os_error(libc::EIO).into())
                }));
                let mut row = jsjson::parse(fixture(0)).unwrap();
                row["transactionId"] = uuid::Uuid::new_v4().to_string().into();
                assert!(write(row).is_err());
            }
            "reordered" => shared.deferred.lock().rows.swap(0, 1),
            "damaged" => shared.deferred.lock().rows[1].0 = "{}".into(),
            "malformed" | "invalid_schema" => {
                let raw = if case == "malformed" { "{" } else { "{}" };
                let mut suffix = shared.deferred.lock();
                suffix.rows[1] = (raw.into(), fingerprint(suffix.start + 1, raw));
            }
            _ => {}
        }
        let read = || shared.events(|h| Ok(counts(h)));
        if matches!(case, "changed" | "uncertain" | "-journal" | "-wal" | "-shm") {
            assert!(read().is_err());
            continue;
        }
        let expected = (5, 2, usize::from(case == "catch_up"));
        assert_eq!(read().unwrap(), expected, "{case}");
        assert_eq!(read().unwrap(), expected, "{case}");
        shared
            .events(|h| {
                assert_eq!(h.state.subjects[0]["lifecycle"], "done");
                assert_eq!(h.state.handoffs[0]["state"], "consumed");
                let closed: usize =
                    h.db.query_row("SELECT count(*) FROM events WHERE NOT active", [], |r| {
                        r.get(0)
                    })?;
                let pending: usize =
                    h.db.query_row("SELECT count(*) FROM pending", [], |r| r.get(0))?;
                assert_eq!((closed, pending), (1, 0));
                Ok(())
            })
            .unwrap();
        assert!(shared.deferred.lock().rows.is_empty());
        if let Some(initial) = pin {
            assert_eq!(counts(&initial.lock()), (0, 0, 1));
        }
    }
}
