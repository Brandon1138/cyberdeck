use cyberdeck_broker::store::*;
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::Path;

const ID: &str = "10000000-0000-4000-8000-000000000001";
const OTHER: &str = "10000000-0000-4000-8000-000000000002";
const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/store");
fn rust(file: &str) -> String {
    fs::read_to_string(Path::new(ROOT).join("rust").join(file)).unwrap()
}
fn write(dir: &Path, file: &str, body: impl AsRef<[u8]>) -> Result<()> {
    let path = dir.join(file);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, body)?;
    Ok(())
}
fn copy_activity(dest: &Path) -> Result<()> {
    for entry in fs::read_dir(Path::new(ROOT).join("ts/activity"))? {
        let entry = entry?;
        fs::copy(entry.path(), dest.join(entry.file_name()))?;
    }
    Ok(())
}

#[test]
fn same_rejections_and_line_numbers_as_typescript() -> Result<()> {
    let ts: Value =
        cyberdeck_broker::jsjson::parse(include_str!("fixtures/store/ts/expected.json"))?;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for case in ts["failures"].as_array().unwrap() {
        let path = case["relative"].as_str().unwrap();
        write(root, path, case["body"].as_str().unwrap())?;
        let result = if path.contains("leases") {
            LeaseStore::new(root).load().map(drop)
        } else if path.contains("coordination") {
            WorkerCoordinationStore::new(root).replay_copy().map(drop)
        } else if path.contains("instructions") {
            InstructionStore::new(root).list(None).map(drop)
        } else {
            OrchestratorNotificationStore::load(root).map(drop)
        };
        match result {
            Ok(()) => assert_eq!(case["code"], "OK", "{case}"),
            Err(error) => {
                if let Some(code) = case.get("code") {
                    assert_eq!(code, error.code(), "{case}");
                }
                assert_eq!(case["line"], json!(error.line()), "{case}");
                let message = case["message"]
                    .as_str()
                    .unwrap()
                    .replace("<state>", &root.to_string_lossy());
                assert_eq!(error.to_string(), message, "{path}");
                if path.contains("coordination") {
                    let evidence = WorkerCoordinationStore::new(root)
                        .read_evidence()
                        .unwrap_err();
                    assert_eq!(evidence.to_string(), message);
                    assert_eq!(evidence.code(), error.code());
                }
            }
        }
    }
    Ok(())
}

#[test]
fn references_cannot_cross_deletes_omissions_or_session_ids() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = "sessions/catalog.jsonl";
    let rows: Vec<Value> = rust(path)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut store = SessionStore::new(dir.path());
    let mut no_prompt = rows[0].clone();
    no_prompt["snapshot"]
        .as_object_mut()
        .unwrap()
        .shift_remove("providerInstructions");
    let mut other = rows[1].clone();
    other["snapshot"]["id"] = OTHER.into();
    let mut wrong = rows[1].clone();
    wrong["snapshot"]["providerInstructions"]["sha256"] = "0".repeat(64).into();
    let mut unknown = rows[1].clone();
    unknown["schemaVersion"] = 3.into();
    let deletion = json!({"eventId":ID,"persistedAt":rows[0]["persistedAt"],"recordType":"session.deleted","sessionId":ID});
    for invalid in [
        vec![&rows[1]],
        vec![&rows[0], &no_prompt, &rows[1]],
        vec![&rows[0], &other],
        vec![&rows[0], &wrong],
        vec![&rows[0], &unknown],
        vec![&rows[0], &deletion, &rows[1]],
    ] {
        write(
            dir.path(),
            path,
            invalid.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )?;
        assert!(store.load().is_err());
    }
    write(
        dir.path(),
        path,
        format!("{}\n{}\n{}\n", rows[0], deletion, rows[0]),
    )?;
    assert_eq!(store.load()?.len(), 1);
    Ok(())
}

#[test]
fn mailbox_rejects_rewrites_and_does_not_publish_partial_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = "orchestration/instructions.jsonl";
    let mut store = InstructionStore::new(dir.path());
    let row: Value = serde_json::from_str(&rust(path))?;
    let mut changed = row.clone();
    changed["message"] = "forged".into();
    write(dir.path(), path, format!("{row}\n{changed}"))?;
    assert_eq!(store.list(None)?.len(), 1);
    files::open_private_append_file(&dir.path().join(path))?.write_all(b"\n")?;
    assert_eq!(
        store.list(None).unwrap_err().code(),
        "INSTRUCTION_ORIGINAL_IMMUTABLE"
    );
    let mut continued = row.clone();
    continued["continuations"] = json!([{"instructionId":row["id"],"originalActorSessionId":OTHER,"originalTargetSessionId":ID,
        "transitionId":"cut","incarnation":1,"generation":1,"effectiveActorSessionId":OTHER,"effectiveTargetSessionId":ID,
        "at":row["createdAt"]}]);
    write(dir.path(), path, format!("{row}\n{continued}\n"))?;
    assert_eq!(
        store.list(None).unwrap_err().code(),
        "INSTRUCTION_CONTINUATION_UNSAFE"
    );
    continued["continuations"][0]["effectiveTargetSessionId"] = OTHER.into();
    write(dir.path(), path, format!("{continued}\n"))?;
    assert_eq!(
        store.list(None).unwrap_err().code(),
        "INSTRUCTION_EXPLICIT_TARGET_IMMUTABLE"
    );
    fs::remove_file(dir.path().join(path))?;
    assert_eq!(store.list(None)?, Vec::<Value>::new());
    Ok(())
}

#[test]
fn legacy_resident_is_never_an_ordinary_binding_and_collisions_are_excluded() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let path = "orchestration/bindings.jsonl";
    let mut store = OrchestratorStore::new(root);
    let primary = rust(path);
    write(
        root,
        path,
        format!("{primary}{{\"key\":\"resident:strigoi\"}}\n"),
    )?;
    assert_eq!(store.list()?.len(), 1);
    assert_eq!(
        store.get("resident:strigoi").unwrap_err().code(),
        "STRIGOI_CORRUPT_STATE"
    );
    let resident = "orchestration/strigoi/records.jsonl";
    write(
        root,
        resident,
        fs::read(Path::new(ROOT).join("ts").join(resident))?,
    )?;
    let mut conflict: Value = serde_json::from_str(&primary)?;
    conflict["sessionId"] = "00000000-0000-4000-8000-000000000005".into();
    write(root, path, format!("{conflict}\n"))?;
    assert!(store.list()?.is_empty());
    assert_eq!(
        store.get("fleet").unwrap_err().code(),
        "STRIGOI_SESSION_CONFLICT"
    );
    Ok(())
}

#[test]
fn transcript_pages_are_committed_only_metadata_accepts_final_line_and_recoverable_ledger_errors()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = "threads/semantic-transcript.jsonl";
    let mut row: Value = serde_json::from_str(&rust(path))?;
    row["cursor"] = 7.into();
    let ledger = format!("threads/turn-ledgers/{ID}.json");
    write(dir.path(), &ledger, "{}")?;
    write(dir.path(), path, format!("\nnot-json\n{row}"))?;
    let mut store = ThreadTranscriptStore::new(dir.path());
    assert_eq!(store.latest_cursor()?, 7);
    assert_eq!(store.changes(0, 100)?["events"], json!([]));
    assert_eq!(store.read_completion_ledger(ID)?["canonicalTurns"], 1);
    assert_eq!(store.rejected_ledgers[ID], "WORKER_LEDGER_INVALID");
    assert_eq!(fs::read_to_string(dir.path().join(&ledger))?, "{}");
    row["cursor"] = 2.into();
    files::open_private_append_file(&dir.path().join(path))?
        .write_all(format!("\n{row}\n").as_bytes())?;
    assert_eq!(store.read(ID, 0, 100)?["nextCursor"], 2);
    assert_eq!(
        store.changes(2, 100)?["events"].as_array().unwrap().len(),
        1
    );
    let mut stored: Value = serde_json::from_str(&rust(&ledger))?;
    stored["sessionId"] = OTHER.into();
    write(dir.path(), &ledger, stored.to_string())?;
    let ledger_store = WorkerLedgerStore::new(dir.path());
    assert_eq!(
        ledger_store.read(ID).unwrap_err().code(),
        "WORKER_LEDGER_CONFLICT"
    );
    fs::remove_file(dir.path().join(&ledger))?;
    symlink(dir.path().join(path), dir.path().join(&ledger))?;
    assert!(matches!(ledger_store.read(ID), Err(StoreError::Io(_))));
    Ok(())
}

#[test]
fn active_tail_is_counted_once_and_retirement_suffix_is_ignored_without_repairing_input()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    copy_activity(root)?;
    let segment = root.join("activity-segment-20.jsonl");
    let retired = root.join("activity-retired.bin");
    files::open_private_append_file(&segment)?.write_all(b"{\xff")?;
    files::open_private_append_file(&retired)?.write_all(b"suffix")?;
    let mut store = AgentActivityStore::open(root)?;
    assert_eq!(store.health()?["dropped"], 3);
    assert_eq!(store.restore_projection()?["prefix"], "fixture-prefix");
    assert!(fs::read(&segment)?.ends_with(b"{\xff"));
    assert!(fs::read(&retired)?.ends_with(b"suffix"));
    fs::write(&retired, [0; 128])?;
    assert!(AgentActivityStore::open(root).is_err());
    Ok(())
}
#[test]
fn activity_rejects_unknown_segments_corrupt_headers_and_altered_frames() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    copy_activity(root)?;
    let mut store = AgentActivityStore::open(root)?;
    assert_eq!(
        store.read(ID, 0, 1001).unwrap_err().code(),
        "ACTIVITY_READ_LIMIT"
    );
    let segment = root.join("activity-segment-2.jsonl");
    let mut bytes = fs::read(&segment)?;
    bytes[10] ^= 1;
    fs::write(&segment, &bytes)?;
    assert_eq!(
        store
            .read("00000000-0000-4000-8000-000000000004", 0, 10)
            .unwrap_err()
            .code(),
        "ACTIVITY_JOURNAL_CHANGED"
    );
    assert!(AgentActivityStore::open(root).is_err());
    assert_eq!(
        store.restore_projection().unwrap_err().code(),
        "ACTIVITY_STORE_UNCERTAIN"
    );
    assert_eq!(store.health()?["uncertain"], true);
    copy_activity(root)?;
    assert_eq!(store.restore_projection()?["generation"], 2);
    assert_eq!(store.health()?["uncertain"], false);
    fs::write(root.join("activity-segment-999.jsonl"), "x")?;
    assert_eq!(
        AgentActivityStore::open(root).err().unwrap().code(),
        "ACTIVITY_UNEXPECTED_SEGMENT"
    );
    fs::remove_file(root.join("activity-health.json"))?;
    assert_eq!(
        AgentActivityStore::open(root).err().unwrap().code(),
        "ACTIVITY_MANIFEST_MISSING"
    );
    Ok(())
}

#[test]
fn ledger_fences_keep_latest_timestamp_and_largest_64_ordinals() {
    let mut index = InstructionTargetIndex::default();
    let at = "2026-01-01T12:00:00Z";
    for i in (1..=68).rev() {
        index.restore(
            ID,
            &[json!({"instructionId":"winner","expectedTurn":i,"renderedAt":at})],
        );
    }
    index.restore(ID,&[json!({"instructionId":"stale","expectedTurn":7,"renderedAt":"2026-01-01T12:59:59+01:00"})]);
    let all = index.read(ID);
    assert_eq!(all.len(), 64);
    assert_eq!(all[0]["expectedTurn"], 68);
    assert_eq!(all[63]["expectedTurn"], 5);
    let ledger = json!({"instructionTargets":all,"canonicalTurns":100,
        "turns":[{"data":{"turnNumber":68,"outcome":"cancelled"}}]});
    let receipt = indexed_instruction_receipt(&json!({"id":"winner"}), &ledger).unwrap();
    assert_eq!(receipt["status"], "cancelled");
    assert_eq!(receipt["expectedTurn"], 68);
    assert!(indexed_instruction_receipt(&json!({"id":"stale"}), &ledger).is_none());
}

#[test]
fn malformed_provider_time_does_not_hide_a_durable_completion() {
    let at = "2026-01-01T12:00:00Z";
    let row = json!({"id":ID});
    let mut ledger = json!({
        "instructionTargets":[{"instructionId":ID,"expectedTurn":1,"renderedAt":at}],
        "canonicalTurns":1,
        "turns":[{"data":{"turnNumber":1}}]
    });
    for when in ["invalid", "2026-01-01T11:59:59Z", at] {
        ledger["turns"][0]["data"]["providerOccurredAt"] = when.into();
        let receipt = indexed_instruction_receipt(&row, &ledger).unwrap();
        assert_eq!(receipt["status"], "completed");
        assert_eq!(receipt["submittedAt"], at);
        assert_eq!(receipt.get("completedAt").is_some(), when == at);
    }
}

#[test]
fn changed_evidence_cannot_reuse_old_cache() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = WorkerCoordinationStore::new(dir.path());
    let file = "orchestration/worker-coordination-v1.jsonl";
    write(
        dir.path(),
        file,
        fs::read(Path::new(ROOT).join("ts").join(file))?,
    )?;
    let ids = std::collections::HashSet::from(["00000000-0000-4000-8000-000000000001".to_owned()]);
    assert!(store.has_evidence_ownership(&ids, "orchestrator:fleet")?);
    assert_eq!(
        store.read_evidence_for(&ids, &Default::default(), None)?["events"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    files::write_atomic_private_file(&store.path, "{bad}\n")?;
    assert!(store.read_evidence().is_err());
    files::write_atomic_private_file(&store.path, "")?;
    assert!(!store.has_evidence_ownership(&ids, "orchestrator:fleet")?);
    Ok(())
}

#[test]
fn activity_legacy_migration_resume_and_prepared_prefix() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let line = rust("activity/activity.jsonl");
    let mut second: Value = serde_json::from_str(&line)?;
    second["sequence"] = 2.into();
    second["sourceKey"] = "second".into();
    let bytes = format!("{line}\n{second}\n");
    write(root, "activity.jsonl", &bytes)?;
    write(
        root,
        "activity-health.json",
        r#"{"sequence":2,"dropped":7}"#,
    )?;
    let mut legacy = AgentActivityStore::open_with_cap(root, 65536)?;
    assert_eq!(legacy.health()?["dropped"], 7);
    assert_eq!(legacy.read_session(ID, 0, 10)?.len(), 2);
    let manifest = json!({"version":2,"through":0,"retiredBytes":0,"retiredHash":"0".repeat(64),"active":0,
        "sealed":[],"sequence":2,"dropped":7,"migrating":true,"migrationTarget":1});
    write(root, "activity-health.json", manifest.to_string())?;
    write(root, "activity-segment-1.jsonl", &line)?;
    let mut resumed = AgentActivityStore::open(root)?;
    assert_eq!(resumed.read_session(ID, 0, 10)?.len(), 2);
    write(root, "activity-segment-1.jsonl", "corrupt")?;
    assert_eq!(
        AgentActivityStore::open(root).err().unwrap().code(),
        "ACTIVITY_SEGMENT_CONFLICT"
    );
    assert_eq!(fs::read_to_string(root.join("activity.jsonl"))?, bytes);
    Ok(())
}

#[test]
fn notification_offsets_distinguish_physical_lf_from_ts_decoded_byte_count() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = "orchestration/orchestrator-notifications-v1.jsonl";
    let ts = cyberdeck_broker::jsjson::parse(include_str!("fixtures/store/ts/expected.json"))?;
    let mut bytes = rust(path).into_bytes();
    let at = bytes.windows(4).position(|s| s == b"done").unwrap();
    bytes[at] = 0xff;
    assert_eq!(bytes.len(), 464);
    bytes.extend_from_slice(b"{xyz");
    write(dir.path(), path, &bytes)?;
    let store = OrchestratorNotificationStore::load(dir.path())?;
    assert_eq!(
        store.list_pending("inbox", 0, 10, None, None)[0]["summary"],
        "�one"
    );
    assert_eq!(store.boundary.committed_bytes, 464);
    assert_eq!(store.boundary.tail_bytes, 4);
    assert_eq!(store.boundary.complete_bytes, 466);
    assert_eq!(ts["damagedBytes"], store.boundary.complete_bytes);
    assert_eq!(fs::read(dir.path().join(path))?, bytes);
    Ok(())
}
