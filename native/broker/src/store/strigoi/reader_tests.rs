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
