use super::*;
use crate::{
    projection::{context::ReadContext, shared::Shared},
    store::{coordination::EVIDENCE_REPLAYS, coordination_write::Writer},
};
use std::{fs, sync::atomic::Ordering};

const CONTROLLER: &str = "orchestrator:resident:strigoi";
const TARGET: &str = "00000000-0000-4000-8000-000000000001";
const OTHER: &str = "00000000-0000-4000-8000-000000000002";
const JOURNAL: &str = "orchestration/worker-coordination-v1.jsonl";

fn fixture() -> Value {
    jsjson::parse(include_str!(
        "../../../tests/oracles/p2-strigoi/inventory.json"
    ))
    .unwrap()
}

fn seed(root: &Path) -> StrigoiStore {
    let seed = fixture();
    fs::create_dir_all(root.join("orchestration/strigoi")).unwrap();
    for path in ["orchestration/strigoi/records.jsonl", JOURNAL] {
        fs::write(
            root.join(path),
            seed["before"][path]["body"].as_str().unwrap(),
        )
        .unwrap();
    }
    StrigoiStore::new(root)
}

fn relevant(store: &StrigoiStore, id: &str) -> bool {
    store.relevant(&[id.to_owned()], Some(CONTROLLER)).unwrap()
}

#[test]
fn live_ownership_follows_publication_and_falls_back_after_failed_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = seed(root);
    let shared = Shared::new(Arc::new(ReadContext {
        state_dir: root.to_owned(),
    }));
    store.attach_relevance(&shared);
    let writer = Writer::default();
    let mut row = jsjson::parse(&fs::read_to_string(root.join(JOURNAL)).unwrap()).unwrap();
    row["events"] = json!([]);
    // As in the writable registry, startup liveness uses a short-lived writer.
    Writer::default().locked(root, &shared, |_| Ok(())).unwrap();
    let queries = || store.readers.durable_queries.load(Ordering::Relaxed);
    let other_handle = StrigoiStore::new(root);
    for _ in 0..8 {
        other_handle
            .record_event(&json!({"sessionId":OTHER}), Some(CONTROLLER))
            .unwrap();
    }
    assert!(relevant(&store, TARGET));
    assert_eq!(queries(), 0);
    row["transactionId"] = Uuid::new_v4().to_string().into();
    row["subjects"][0]["resources"]["sessionId"] = OTHER.into();
    writer
        .locked(root, &shared, |j| j.append(row.clone()))
        .unwrap();
    assert!(relevant(&store, OTHER));
    assert!(!relevant(&store, TARGET));
    assert_eq!(queries(), 0);
    // Deletion must still consult the validated journal.
    assert!(store.before_delete(OTHER, Some(CONTROLLER)).is_err());
    assert_eq!(queries(), 1);

    let publication = shared.publication.get().unwrap();
    *publication.before_sync.lock() = Some(Box::new(|| Err(StoreError::Invalid("INJECTED"))));
    row["transactionId"] = Uuid::new_v4().to_string().into();
    row["subjects"][0]["resources"]["sessionId"] = TARGET.into();
    assert!(writer.locked(root, &shared, |j| j.append(row)).is_err());
    // The failed close left a complete LF. Like TS, consult disk, never
    // publish a speculative ownership answer.
    assert!(relevant(&store, TARGET));
    assert_eq!(queries(), 2);
    *publication.before_sync.lock() = None;
    writer.locked(root, &shared, |_| Ok(())).unwrap();
    assert!(relevant(&store, TARGET));
    assert_eq!(queries(), 2);
    fs::write(root.join("replacement"), "broken\n").unwrap();
    fs::rename(root.join("replacement"), root.join(JOURNAL)).unwrap();
    assert_eq!(
        store
            .relevant(&[OTHER.into()], Some(CONTROLLER))
            .unwrap_err()
            .code(),
        "STORE_CORRUPT"
    );
    assert_eq!(queries(), 3);
}

#[test]
fn unchanged_durable_reads_share_one_replay_replacement_requires_another() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = seed(root);
    let baseline = EVIDENCE_REPLAYS.get();
    for _ in 0..8 {
        assert!(relevant(&StrigoiStore::new(root), TARGET));
    }
    assert_eq!(EVIDENCE_REPLAYS.get(), baseline + 1);
    let content = fs::read_to_string(root.join(JOURNAL)).unwrap();
    fs::write(root.join("replacement"), content.replace(TARGET, OTHER)).unwrap();
    fs::rename(root.join("replacement"), root.join(JOURNAL)).unwrap();
    assert!(!relevant(&store, TARGET));
    assert!(relevant(&store, OTHER));
    store.capture_sources(Some(CONTROLLER)).unwrap();
    store.capture_sources(Some(CONTROLLER)).unwrap();
    assert_eq!(EVIDENCE_REPLAYS.get(), baseline + 2);
}

#[test]
fn coordination_growth_keeps_transaction_history_and_rejects_duplicate_suffix() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let store = seed(tmp.path());
    let path = tmp.path().join(JOURNAL);
    let mut row = jsjson::parse(&fs::read_to_string(&path).unwrap()).unwrap();
    let capture = || store.capture_sources(Some(CONTROLLER));
    let before = EVIDENCE_REPLAYS.get();
    capture().unwrap();
    let append = |row: &Value| {
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&wire::line(row).unwrap())
            .unwrap()
    };
    let initial = row.clone();
    row["transactionId"] = Uuid::new_v4().to_string().into();
    row["events"] = json!([]);
    append(&row);
    capture().unwrap();
    assert_eq!(EVIDENCE_REPLAYS.get(), before + 1);
    append(&initial);
    for _ in 0..2 {
        let err = capture().unwrap_err();
        assert_eq!(err.code(), "DUPLICATE_TRANSACTION_ID");
        assert_eq!(err.line(), Some(3));
    }
}

#[test]
fn repeated_capture_confirms_once_but_rechecks_durable_head_and_missing_prefix() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let store = StrigoiStore::new(tmp.path());
    let dir = tmp.path().join("orchestration/strigoi");
    let head = dir.join("sources.jsonl.head");
    let log = dir.join("sources.jsonl");
    let capture = |id| store.capture("turn", id, &json!("test"), &[TARGET.into()]);
    capture("A").unwrap();
    let old = fs::read(&head).unwrap();
    let prefix = fs::read(&log).unwrap();
    capture("B").unwrap();
    capture("B").unwrap();
    let new = fs::read(&head).unwrap();
    let open = fs::File::open(&head).unwrap();
    for _ in 0..8 {
        capture("B").unwrap();
    }
    assert_eq!(
        open.metadata().unwrap().ino(),
        head.metadata().unwrap().ino()
    );
    fs::write(&head, old).unwrap();
    capture("B").unwrap();
    assert_eq!(fs::read(&head).unwrap(), new);
    fs::write(&log, prefix).unwrap();
    assert_eq!(capture("A").unwrap_err().code(), "STRIGOI_CORRUPT_PINS");
}

#[test]
fn append_during_evidence_read_retries_only_the_read_and_rebuilds_projection() {
    let tmp = tempfile::tempdir().unwrap();
    let store = StrigoiStore::new(tmp.path());
    let path = tmp.path().join("threads/semantic-transcript.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"").unwrap();
    let calls = std::cell::Cell::new(0);
    let boundary = store
        .transcript(|_| {
            let length = path.metadata().unwrap().len();
            if calls.replace(calls.get() + 1) == 0 {
                std::fs::write(&path, b"\n").unwrap();
            }
            Ok(length)
        })
        .unwrap();
    assert_eq!(boundary, 1);
    assert_eq!(calls.get(), 2);
}

#[test]
fn evidence_races_fail_closed_on_rotation_rewrite_or_unbounded_growth() {
    use std::io::Write;
    for (mode, expected_calls) in [("rotate", 1), ("rewrite", 1), ("grow", 3)] {
        let tmp = tempfile::tempdir().unwrap();
        let store = StrigoiStore::new(tmp.path());
        let path = tmp.path().join("threads/semantic-transcript.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"\n").unwrap();
        let calls = std::cell::Cell::new(0);
        let error = store
            .transcript(|_| {
                calls.set(calls.get() + 1);
                match mode {
                    "rotate" => {
                        std::fs::rename(&path, path.with_extension("old")).unwrap();
                        std::fs::write(&path, b"\n\n").unwrap();
                    }
                    "rewrite" => std::fs::write(&path, b"x").unwrap(),
                    _ => std::fs::OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .unwrap()
                        .write_all(b"\n")
                        .unwrap(),
                }
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(error, StoreError::Changed(_)));
        assert_eq!(calls.get(), expected_calls);
    }
}

#[test]
fn catalog_growth_during_recovery_retries_only_the_disposable_read() {
    use std::{cell::Cell, io::Write};
    for across_both in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = StrigoiStore::new(root);
        let catalog = root.join("sessions/catalog.jsonl");
        let transcript = root.join("threads/semantic-transcript.jsonl");
        for file in [&catalog, &transcript] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"\n").unwrap();
        }
        let count = Cell::new(0);
        let stable = store
            .transcript(|_| {
                let lengths = [catalog.metadata()?.len(), transcript.metadata()?.len()];
                if count.replace(count.get() + 1) == 0 {
                    fs::OpenOptions::new()
                        .append(true)
                        .open(&catalog)?
                        .write_all(b"\n")?;
                    if across_both {
                        fs::OpenOptions::new()
                            .append(true)
                            .open(&transcript)?
                            .write_all(b"\n")?;
                    }
                }
                Ok(lengths)
            })
            .unwrap();
        assert_eq!(stable, [2, if across_both { 2 } else { 1 }]);
        assert_eq!(count.get(), 2);
    }
}

#[test]
fn catalog_races_never_retry_invalid_reads_rewrites_rotation_or_persistent_churn() {
    use std::{cell::Cell, io::Write};
    for mode in [
        "invalid", "rotation", "rewrite", "truncate", "segment", "churn",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let store = StrigoiStore::new(tmp.path());
        let catalog = tmp.path().join("sessions/catalog.jsonl");
        let segment = tmp.path().join("threads/semantic-transcript.1.jsonl");
        for file in [&catalog, &segment] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"\n").unwrap();
        }
        let calls = Cell::new(0);
        let result = store.transcript(|_| {
            calls.set(calls.get() + 1);
            let append = |file: &Path| {
                fs::OpenOptions::new()
                    .append(true)
                    .open(file)?
                    .write_all(b"\n")
            };
            match mode {
                "invalid" => {
                    append(&catalog)?;
                    return Err(StoreError::Invalid("bad catalog"));
                }
                "rotation" => {
                    fs::rename(&catalog, catalog.with_extension("prior"))?;
                    fs::write(&catalog, b"\n\n")?;
                }
                "rewrite" => fs::write(&catalog, b"x")?,
                "truncate" => fs::write(&catalog, b"")?,
                "segment" => {
                    append(&catalog)?;
                    append(&segment)?;
                }
                _ => append(&catalog)?,
            }
            Ok(())
        });
        if mode == "invalid" {
            assert!(matches!(result, Err(StoreError::Invalid("bad catalog"))));
        } else {
            assert!(matches!(result, Err(StoreError::Changed(_))), "{mode}");
        }
        assert_eq!(calls.get(), if mode == "churn" { 3 } else { 1 }, "{mode}");
    }
}

#[test]
fn transcript_rotation_and_same_length_edits_replace_hydrated_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = seed(root);
    fs::create_dir(root.join("threads")).unwrap();
    let path = root.join("threads/semantic-transcript.jsonl");
    let line = |cursor| {
        wire::line(
            &json!({"sessionId":TARGET,"id":TARGET,"kind":"turn","cursor":cursor,
        "source":"provider","occurredAt":"2026-12-15T00:00:00.000Z","data":{}}),
        )
        .unwrap()
    };
    let latest = || store.transcript(|t| t.latest_cursor()).unwrap();
    fs::write(&path, line(1)).unwrap();
    assert_eq!(latest(), 1);
    fs::write(&path, line(2)).unwrap();
    assert_eq!(latest(), 2);
    fs::rename(&path, root.join("threads/semantic-transcript.1.jsonl")).unwrap();
    fs::write(&path, line(3)).unwrap();
    assert_eq!(latest(), 3);
    fs::remove_file(&path).unwrap();
    assert_eq!(latest(), 2);
}
