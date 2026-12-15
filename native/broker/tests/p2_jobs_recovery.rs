use cyberdeck_broker::{
    jsjson,
    store::{
        artifacts::ArtifactStore,
        budgets::{AdmissionScheduler, BudgetLedger},
        control_leases::WorktreeLeaseManager,
        jobs::{JobControlPlane, JobStore, Sources},
        workflows::WorkflowStore,
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::symlink,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tempfile::tempdir;
use uuid::Uuid;

const A: &str = "10000000-0000-4000-8000-000000000001";
const B: &str = "10000000-0000-4000-8000-000000000002";
const AT: &str = "2026-12-15T00:00:00.123Z";
fn clock() -> (Arc<AtomicBool>, Sources) {
    let advanced = Arc::new(AtomicBool::new(false));
    let now = advanced.clone();
    (
        advanced,
        Sources::new(
            move || {
                if now.load(Ordering::Acquire) {
                    "2026-12-15T00:00:01.123Z".into()
                } else {
                    AT.into()
                }
            },
            || Uuid::new_v4().to_string(),
        ),
    )
}

#[test]
fn leases_canonicalize_expire_and_fence() {
    let root = tempdir().unwrap();
    let alias = root.path().join("alias");
    symlink(root.path(), &alias).unwrap();
    let (advance, source) = clock();
    let mut leases = WorktreeLeaseManager::new(root.path(), source)
        .with_default_ttl(1000)
        .unwrap();
    let mut request = json!({"repositoryPath":root.path(),"worktreePath":alias,"holderJobId":A,"access":"workspace-write"});
    let first = leases.acquire(&request).unwrap();
    request["worktreePath"] = json!(root.path());
    request["holderJobId"] = json!(B);
    assert_eq!(
        leases.acquire(&request).unwrap_err().code(),
        "LEASE_CONFLICT"
    );
    assert!(leases.validate(&first).unwrap());
    advance.store(true, Ordering::Release);
    assert!(!leases.validate(&first).unwrap());
    let second = leases.acquire(&request).unwrap();
    assert_eq!(second["fencingToken"], 2);
    assert_eq!(leases.release(&first).unwrap_err().code(), "STALE_LEASE");
    assert_eq!(
        leases.find_by_job(B),
        leases.find_by_owner(&format!("job:{B}"))
    );
    let mut stale = second.clone();
    stale["ownerKey"] = "wrong".into();
    assert_eq!(
        leases.renew(&stale, None).unwrap_err().code(),
        "STALE_LEASE"
    );
    assert_eq!(
        leases.release(&second).unwrap(),
        leases.release(&second).unwrap()
    );
    assert!(leases.recover().unwrap().is_empty());
}

#[test]
fn artifacts_validate_descriptor_path_length_and_inline_content() {
    let root = tempdir().unwrap();
    let store = ArtifactStore::new(root.path());
    let p = json!({"name":"note","mediaType":"text/plain"});
    let stored = store.put(b"1234", &p).unwrap();
    let descriptor = &stored["descriptor"];
    let id = descriptor["id"].as_str().unwrap();
    assert_eq!(store.resolve(descriptor).unwrap(), b"1234");
    let small = ArtifactStore::new(root.path()).with_limits(4, 3);
    assert_eq!(small.get(id).unwrap_err().code(), "ARTIFACT_TOO_LARGE");
    assert_eq!(
        small.put(b"12345", &p).unwrap_err().code(),
        "ARTIFACT_TOO_LARGE"
    );
    let mut d = descriptor.clone();
    d["name"] = "changed".into();
    assert_eq!(store.resolve(&d).unwrap_err().code(), "ARTIFACT_CORRUPT");
    d["content"] = json!({"kind":"external","uri":"urn:opaque"});
    assert_eq!(
        store.resolve(&d).unwrap_err().code(),
        "ARTIFACT_EXTERNAL_UNRESOLVED"
    );
    d["content"] = json!({"kind":"inline","mediaType":"text/plain","text":"1234"});
    assert_eq!(store.resolve(&d).unwrap(), b"1234");
    let path = root.path().join(format!("artifacts/metadata/{id}.json"));
    let mut row = jsjson::parse(&fs::read_to_string(&path).unwrap()).unwrap();
    row["descriptor"]["content"]["path"] = json!(root.path().join("unrelated"));
    fs::write(&path, jsjson::stringify(&row).unwrap()).unwrap();
    assert_eq!(store.get(id).unwrap_err().code(), "ARTIFACT_PATH_ESCAPE");
    row["descriptor"] = descriptor.clone();
    row["descriptor"]["byteLength"] = json!(0);
    fs::write(&path, jsjson::stringify(&row).unwrap()).unwrap();
    assert!(
        store
            .get(id)
            .unwrap_err()
            .to_string()
            .contains("byte length does not match")
    );
    fs::write(&path, "{").unwrap();
    assert_eq!(store.get(id).unwrap_err().code(), "ARTIFACT_CORRUPT");
    assert_eq!(fs::read_to_string(path).unwrap(), "{");
}

#[test]
fn torn_suffix_is_ignored_then_preserved_even_if_next_replay_fails() {
    let root = tempdir().unwrap();
    let store = JobStore::new(root.path(), Sources::default());
    let path = root.path().join("control-plane/jobs.jsonl");
    let fixture = jsjson::parse(include_str!("oracles/p2-jobs/jobs.json")).unwrap();
    let valid = fixture["before"][1]["body"].as_str().unwrap();
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("{valid}{{")).unwrap();
    assert_eq!(store.load().unwrap().len(), 1);
    let mut plane = JobControlPlane::new(root.path(), &Value::Null, Sources::default());
    plane.recover().unwrap();
    let mut leases = WorktreeLeaseManager::new(root.path(), Sources::default());
    let artifacts = ArtifactStore::new(root.path());
    let report = plane
        .reconcile(&mut leases, &artifacts, &Default::default())
        .unwrap();
    assert_eq!(report["findings"][0]["kind"], "unverifiable-in-flight-job");
    let damaged = fs::read_to_string(&path).unwrap();
    assert!(damaged.starts_with(&format!("{valid}{{{{")));
    assert_eq!(store.load().unwrap_err().line(), Some(2));
    fs::write(&path, valid.repeat(2)).unwrap();
    assert_eq!(store.load().unwrap_err().code(), "DUPLICATE_EVENT_ID");
    fs::write(
        &path,
        valid.replacen("\"schemaVersion\":1", "\"schemaVersion\":2", 1),
    )
    .unwrap();
    assert_eq!(
        store.load().unwrap_err().code(),
        "SCHEMA_VERSION_UNSUPPORTED"
    );
    fs::write(path, "\n").unwrap();
    assert_eq!(
        store.load().unwrap_err().to_string(),
        "Blank record at line 1"
    );
}

#[test]
fn workflow_messages_strip_extensions_and_replay_only_complete_rows() {
    let root = tempdir().unwrap();
    let store = WorkflowStore::new(root.path(), Sources::default());
    let message = json!({"id":A,"cursor":1,"runId":B,"messageId":A,"fromSessionId":A,"toSessionId":B,"text":" x ","hop":0,"createdAt":AT,"extension":true});
    store.put_message(&message).unwrap();
    let path = root.path().join("orchestration/workflow-messages.jsonl");
    let body = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("\n{body}{{")).unwrap();
    let rows = store.messages(B).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["text"], "x");
    assert_eq!(rows[0]["wake"], false);
    assert!(rows[0].get("extension").is_none());
    assert!(store.messages(A).unwrap().is_empty());
}

#[test]
fn queue_skips_saturated_buckets_and_preserves_arrival_order() {
    let mut scheduler = AdmissionScheduler::new(
        json!({"schemaVersion":1,"maxConcurrentPerRepository":1}),
        Sources::default(),
    );
    for (job, repo, provider) in [
        ("z", "/a", "codex"),
        ("a", "/a", "codex"),
        ("b", "/b", "claude"),
        ("c", "/c", "codex"),
    ] {
        scheduler
            .enqueue(json!({"jobId":job,"repositoryKey":repo,"provider":provider,"enqueuedAt":AT}))
    }
    assert!(scheduler.admit_next().is_none());
    scheduler.set_open(true);
    assert_eq!(scheduler.admit_next().unwrap()["jobId"], "z");
    assert_eq!(scheduler.admit_next().unwrap()["jobId"], "c");
    assert!(scheduler.admit_next().is_none());
    assert_eq!(
        scheduler.snapshot()["queued"][1]["blockedBy"],
        "CLAUDE_LAUNCH_REQUIRES_EXPLICIT_MODEL"
    );
    assert!(scheduler.release("z"));
    assert!(!scheduler.release("z"));
    assert_eq!(scheduler.admit_next().unwrap()["jobId"], "a");
}

#[test]
fn unknown_usage_and_elapsed_time_fail_closed_but_debits_are_idempotent() {
    let (advance, source) = clock();
    let mut ledger = BudgetLedger::new(
        json!({"schemaVersion":1,"maxWallClockMs":1000,"maxTotalTokens":5}),
        source,
    );
    ledger.admit(A, A).unwrap();
    ledger.admit(A, A).unwrap();
    ledger.settle(
        A,
        A,
        &json!({"artifacts":[{"byteLength":3},{}]}),
        &Value::Null,
    );
    ledger.settle(A, A, &Value::Null, &json!({"totalTokens":3}));
    assert_eq!(ledger.admit(A, B), Err("UNPROVABLE_TOKEN_USAGE"));
    let usage = &ledger.report()["scopes"][0]["usage"];
    assert_eq!(usage["jobsStarted"], 1);
    assert_eq!(usage["jobsSettled"], 1);
    assert_eq!(usage["artifactBytes"], 3);
    assert!(usage.get("totalTokens").is_none());
    advance.store(true, Ordering::Release);
    assert_eq!(ledger.admit(A, B), Err("MAX_WALL_CLOCK_MS"));
}

#[test]
fn reconcile_large_delegated_results_preserves_references() {
    use std::io::Write;
    let root = tempdir().unwrap();
    let fixture = jsjson::parse(include_str!("oracles/p2-jobs/jobs.json")).unwrap();
    let mut row = jsjson::parse(
        fixture["after"][1]["body"]
            .as_str()
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    let dir = root.path().join("control-plane");
    fs::create_dir(&dir).unwrap();
    let mut file = fs::File::create(dir.join("jobs.jsonl")).unwrap();
    let metadata = root.path().join("artifacts/metadata");
    fs::create_dir_all(&metadata).unwrap();
    let count = if std::env::var_os("P2_JOBS_RSS").is_some() {
        96
    } else {
        4
    };
    for _ in 0..count {
        let id = Uuid::new_v4().to_string();
        row["eventId"] = Uuid::new_v4().to_string().into();
        let state = &mut row["state"];
        state["idempotencyKey"] = json!(id);
        state["record"]["id"] = json!(id);
        state["reportBack"]["jobId"] = json!(id);
        let artifact = &mut state["record"]["lifecycle"]["result"]["artifacts"][0];
        artifact["id"] = json!(id);
        artifact["content"]["text"] = "a".repeat(256 * 1024).into();
        artifact["byteLength"] = json!(256 * 1024);
        state["reportBack"]["result"] = state["record"]["lifecycle"]["result"].clone();
        fs::write(metadata.join(format!("{id}.json")), "{}").unwrap();
        writeln!(file, "{}", jsjson::stringify(&row).unwrap()).unwrap();
    }
    drop(file);
    let mut plane = JobControlPlane::new(root.path(), &Value::Null, Sources::default());
    plane.recover().unwrap();
    let mut leases = WorktreeLeaseManager::new(root.path(), Sources::default());
    let artifacts = ArtifactStore::new(root.path());
    let report = plane
        .reconcile(&mut leases, &artifacts, &Default::default())
        .unwrap();
    assert_eq!(report["findings"], json!([]));
    assert_eq!(report["quarantinedJobIds"], json!([]));
    assert!(
        plane
            .snapshot(row["state"]["record"]["id"].as_str().unwrap())
            .is_some()
    );
}

#[test]
fn inventory_ignores_blob_aliases_but_reads_stay_inside_state() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let store = ArtifactStore::new(root.path());
    let record = store
        .put(
            b"verified",
            &json!({"name":"note","mediaType":"text/plain"}),
        )
        .unwrap();
    let id = record["descriptor"]["id"].as_str().unwrap();
    let blobs = root.path().join("artifacts/sha256");
    fs::rename(&blobs, outside.path().join("copy")).unwrap();
    symlink(outside.path().join("copy"), &blobs).unwrap();
    assert_eq!(store.list_ids().unwrap(), [id]);
    assert_eq!(store.get(id).unwrap_err().code(), "ARTIFACT_PATH_ESCAPE");
    fs::remove_file(&blobs).unwrap();
    symlink("../missing", &blobs).unwrap();
    assert_eq!(store.list_ids().unwrap(), [id]);
    assert_eq!(store.get(id).unwrap_err().code(), "ARTIFACT_MISSING");
}
