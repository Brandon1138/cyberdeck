//! Writer invariants beyond the oracle's small method fixtures.
use cyberdeck_broker::{
    jsjson,
    methods::sessions::{Model, compact_catalog_on_startup, handle, recover_catalog_on_startup},
    projection::{context::ReadContext, sessions::Sessions},
    store::{FleetDetachStore, SessionStore},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    sync::Arc,
};
const ONE: &str = "10000000-0000-4000-8000-000000000001";
const TWO: &str = "10000000-0000-4000-8000-000000000002";

fn record() -> Value {
    let fixture = jsjson::parse(include_str!("oracles/p2-fleet/edits.json")).unwrap();
    let line = fixture["before"][1]["body"]
        .as_str()
        .unwrap()
        .lines()
        .next()
        .unwrap();
    jsjson::parse(line).unwrap()["snapshot"].take()
}
fn model(root: &Path) -> Model {
    Model::writable(Arc::new(
        Sessions::open(Arc::new(ReadContext {
            state_dir: root.to_owned(),
        }))
        .unwrap(),
    ))
}

#[test]
fn identical_reopen_repairs_permissions_and_revalidates_same_length_replacements() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("sessions/catalog.jsonl");
    let r = record();
    let mut store = SessionStore::new(t.path());
    store.put(&r).unwrap();
    let first = fs::read_to_string(&path).unwrap();
    let stamp = path.metadata().unwrap().modified().unwrap();
    store.put(&r).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), first);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let mut store = SessionStore::new(t.path());
    store.put(&r).unwrap();
    assert_eq!(path.metadata().unwrap().modified().unwrap(), stamp);
    assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o600);
    let edited = first.replace("First", "Other");
    assert_ne!(first, edited);
    fs::write(&path, &edited).unwrap();
    store.put(&r).unwrap();
    assert_eq!(store.load().unwrap().as_slice(), std::slice::from_ref(&r));
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
    let replacement = t.path().join("replacement");
    fs::write(&replacement, edited.as_bytes()).unwrap();
    fs::rename(replacement, &path).unwrap();
    assert_eq!(
        store.compact(&[]).unwrap_err().to_string(),
        "Session catalog changed"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    store.put(&r).unwrap();
    assert_eq!(store.load().unwrap(), [r]);
}

#[test]
fn field_definitions_refresh_independently_and_delete_resets_both() {
    let t = tempfile::tempdir().unwrap();
    let mut s = SessionStore::new(t.path());
    let path = t.path().join("sessions/catalog.jsonl");
    let mut r = record();
    s.put(&r).unwrap();
    r["launchRecord"]["mode"] = "resume".into();
    s.put(&r).unwrap();
    r.as_object_mut()
        .unwrap()
        .shift_remove("providerInstructions");
    s.put(&r).unwrap();
    r["providerInstructions"] = "another".into();
    s.put(&r).unwrap();
    s.delete(ONE).unwrap();
    s.put(&r).unwrap();
    let rows = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| jsjson::parse(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 6);
    assert!(rows[1]["snapshot"]["providerInstructions"]["sha256"].is_string());
    assert_eq!(rows[1]["snapshot"]["launchRecord"]["mode"], "resume");
    assert!(rows[2]["snapshot"].get("providerInstructions").is_none());
    assert!(rows[2]["snapshot"]["launchRecord"]["sha256"].is_string());
    assert_eq!(rows[3]["snapshot"]["providerInstructions"], "another");
    assert_eq!(rows[5]["snapshot"], r);
    assert_eq!(s.load().unwrap(), [r]);
}

#[test]
fn corrupt_committed_prefix_prevents_append_or_compaction() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("sessions/catalog.jsonl");
    let mut s = SessionStore::new(t.path());
    let mut r = record();
    s.put(&r).unwrap();
    r["name"] = "updated".into();
    s.put(&r).unwrap();
    let invalid = fs::read_to_string(&path).unwrap().replace("保持", "破壊");
    fs::write(&path, &invalid).unwrap();
    assert_eq!(
        s.put(&r).unwrap_err().to_string(),
        "Invalid session catalog record at line 2"
    );
    assert!(s.compact_if_needed().is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
}

#[test]
fn offline_compaction_counts_blank_commits_and_uncommitted_bytes_separately() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("sessions/catalog.jsonl");
    let mut store = SessionStore::new(t.path());
    store.put(&record()).unwrap();
    let committed = path.metadata().unwrap().len();
    let tail = b"\n \n{\"schema";
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(tail)
        .unwrap();
    let report = store.compact_current_catalog().unwrap();
    assert_eq!(
        report,
        json!({
            "before":{"lines":3,"bytes":committed + tail.len() as u64},
            "after":{"lines":1,"bytes":committed},
        })
    );
    assert_eq!(path.metadata().unwrap().len(), committed);
    assert_eq!(store.load().unwrap(), [record()]);
}

#[test]
fn unavailable_executor_never_splices_recovery_onto_unresolved_torn_evidence() {
    let t = tempfile::tempdir().unwrap();
    let fixture = jsjson::parse(include_str!("oracles/p2-fleet/container.json")).unwrap();
    for entry in fixture["before"].as_array().unwrap() {
        let path = t.path().join(entry["path"].as_str().unwrap());
        if let Some(body) = entry["body"].as_str() {
            fs::write(path, body).unwrap();
        } else {
            fs::create_dir(path).unwrap();
        }
    }
    let path = t.path().join("worker-executions.jsonl");
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"ref\":")
        .unwrap();
    let before = fs::read(&path).unwrap();
    let err = handle(
        &model(t.path()),
        "session.delete",
        &json!({"sessionId":ONE}),
    )
    .unwrap_err();
    assert_eq!(err.code, "EXECUTOR_UNAVAILABLE");
    assert_eq!(before, fs::read(path).unwrap());
    assert_eq!(SessionStore::new(t.path()).load().unwrap().len(), 1);
}

#[test]
fn threshold_crossing_put_is_published_in_the_replacement_itself() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("sessions/catalog.jsonl");
    let mut s = SessionStore::new(t.path());
    let mut r = record();
    s.put(&r).unwrap();
    let before = path.metadata().unwrap();
    {
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        // Leave just one byte below the real production floor. Blanks are
        // valid catalog lines and still count toward the chained proof.
        let mut left = 64 * 1024 * 1024 - 1 - before.len() as usize;
        let spaces = vec![b' '; 65535];
        while left > 0 {
            let n = left.min(spaces.len() + 1);
            f.write_all(&spaces[..n - 1]).unwrap();
            f.write_all(b"\n").unwrap();
            left -= n;
        }
    }
    assert_eq!(path.metadata().unwrap().len(), 64 * 1024 * 1024 - 1);
    r["name"] = "newest".into();
    s.put(&r).unwrap();
    let after = path.metadata().unwrap();
    assert_ne!(before.ino(), after.ino());
    assert_eq!(after.mode() & 0o7777, 0o600);
    let body = fs::read_to_string(&path).unwrap();
    assert_eq!(body.lines().count(), 1);
    assert!(!body.contains("sha256"));
    assert_eq!(SessionStore::new(t.path()).load().unwrap(), [r]);
}

#[test]
fn long_chain_refreshes_both_definitions_without_rewriting_history() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("sessions/catalog.jsonl");
    let mut s = SessionStore::new(t.path());
    let mut r = record();
    s.put(&r).unwrap();
    let mut filler = fs::OpenOptions::new().append(true).open(&path).unwrap();
    filler.write_all(&vec![b' '; 512 * 1024]).unwrap();
    filler.write_all(b"\n").unwrap();
    r["name"] = "inline".into();
    s.put(&r).unwrap();
    let body = fs::read_to_string(path).unwrap();
    assert_eq!(body.lines().count(), 3);
    assert!(!body.contains("sha256"));
}

#[test]
fn startup_skip_then_recover_and_preserve_original_for_migration() {
    let t = tempfile::tempdir().unwrap();
    let mut s = SessionStore::new(t.path());
    let mut active = record();
    active["executionState"] = "active".into();
    active["exitCode"] = Value::Null;
    s.put(&active).unwrap();
    let mut old = record();
    old["id"] = TWO.into();
    old["updatedAt"] = "2001-01-01T00:00:00.000Z".into();
    s.put(&old).unwrap();
    let held =
        compact_catalog_on_startup(&mut s, &json!({}), 1767225600000, &Default::default(), true)
            .unwrap();
    assert_eq!(held.len(), 2);
    assert_eq!(s.load().unwrap(), held);
    let retained = compact_catalog_on_startup(
        &mut s,
        &json!({}),
        1767225600000,
        &Default::default(),
        false,
    )
    .unwrap();
    recover_catalog_on_startup(&mut s, &retained).unwrap();
    assert_eq!(retained, [active]);
    let recovered = s.load().unwrap();
    assert_eq!(recovered[0]["executionState"], "cancelled");
    assert_eq!(recovered[0]["attentionState"], "interrupted");
    assert_eq!(recovered[0]["exitCode"], -1);
}

#[test]
fn clear_only_the_observed_detach_and_never_erase_a_newer_target() {
    let t = tempfile::tempdir().unwrap();
    let s = FleetDetachStore::new(t.path());
    s.record(" operator ", ONE).unwrap();
    s.record("operator", TWO).unwrap();
    s.clear("operator", ONE).unwrap();
    assert_eq!(
        s.latest_session_id("operator").unwrap().as_deref(),
        Some(TWO)
    );
    s.clear("operator", TWO).unwrap();
    assert_eq!(s.latest_session_id("operator").unwrap(), None);
}

#[test]
fn serialized_toggles_read_the_last_commit_and_rename_slices_utf16() {
    let t = tempfile::tempdir().unwrap();
    SessionStore::new(t.path()).put(&record()).unwrap();
    let m = model(t.path());
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| handle(&m, "session.togglePin", &json!({"sessionId":ONE})).unwrap());
        }
    });
    let r = handle(
        &m,
        "session.rename",
        &json!({"sessionId":ONE,"name":format!("x{}","🦀".repeat(60))}),
    )
    .unwrap();
    assert_eq!(r["pinned"], false);
    assert_eq!(jsjson::utf16_len(r["name"].as_str().unwrap()), 120);
    assert!(
        jsjson::stringify(&r["name"])
            .unwrap()
            .ends_with("\\ud83e\"")
    );
    assert_eq!(SessionStore::new(t.path()).load().unwrap(), [r]);
}

#[test]
fn delete_refuses_unfinished_and_protected_threads_before_side_effects() {
    let t = tempfile::tempdir().unwrap();
    let mut s = SessionStore::new(t.path());
    let mut r = record();
    r["exitCode"] = Value::Null;
    s.put(&r).unwrap();
    let m = model(t.path());
    let delete = || handle(&m, "session.delete", &json!({"sessionId":ONE})).unwrap_err();
    assert_eq!(delete().code, "SESSION_STILL_ACTIVE");
    let dir = t.path().join("orchestration/strigoi");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("evidence-safety.json.initialized"), "1\n").unwrap();
    // Loss of an initialized safety file is a storage error, distinct from
    // a verified reference. Both must prevent deletion before activity checks.
    let missing = delete();
    assert_eq!(missing.code, "INTERNAL_ERROR");
    assert_eq!(missing.message, "STRIGOI_EVIDENCE_SAFETY_MISSING");
    fs::remove_file(dir.join("evidence-safety.json.initialized")).unwrap();
    cyberdeck_broker::store::strigoi::StrigoiStore::new(t.path())
        .retain(&[ONE.into()])
        .unwrap();
    assert_eq!(delete().code, "STRIGOI_EVIDENCE_REFERENCED");
    assert_eq!(s.load().unwrap(), [r]);
    assert!(!t.path().join("events.jsonl").exists());
    assert!(!t.path().join("threads").exists());
}

#[test]
fn failed_detach_append_keeps_the_ts_rejected_tail_until_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let store = FleetDetachStore::new(dir.path());
    let path = dir.path().join("ui/fleet-detaches.jsonl");
    fs::create_dir_all(&path).unwrap();
    let initial = store.record("operator", ONE).unwrap_err();
    fs::remove_dir(&path).unwrap();
    assert_eq!(
        store.record("operator", TWO).unwrap_err().to_string(),
        initial.to_string()
    );
    assert!(!path.exists());
    FleetDetachStore::new(dir.path())
        .record("operator", TWO)
        .unwrap();
}

#[test]
fn held_safety_state_prevents_startup_cleanup_even_without_a_supplied_hold() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(dir.path());
    let mut r = record();
    r["updatedAt"] = "2001-01-01T00:00:00.000Z".into();
    store.put(&r).unwrap();
    let proof = dir.path().join("orchestration/strigoi");
    fs::create_dir_all(&proof).unwrap();
    fs::write(proof.join("evidence-safety.json"), "{}").unwrap();
    let records = compact_catalog_on_startup(
        &mut store,
        &json!({}),
        1767225600000,
        &Default::default(),
        false,
    )
    .unwrap();
    assert_eq!(records, [r]);
    assert_eq!(store.load().unwrap(), records);
    assert!(!dir.path().join("threads").exists());
}

#[test]
fn non_bmp_launch_bound_on_write_compaction_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(dir.path());
    let mut row = record();
    row["launchRecord"]["args"] = json!(["🦀".repeat(4096)]);
    store.put(&row).unwrap();
    store.compact(std::slice::from_ref(&row)).unwrap();
    assert_eq!(SessionStore::new(dir.path()).load().unwrap(), [row.clone()]);
    row["launchRecord"]["args"] = json!(["🦀".repeat(4097)]);
    assert!(store.put(&row).is_err());
    assert!(store.compact(&[row]).is_err());
}

#[test]
fn conflicting_ledger_is_quarantined_only_by_a_writer() {
    use cyberdeck_broker::store::ThreadTranscriptStore;
    let dir = tempfile::tempdir().unwrap();
    let ledgers = dir.path().join("threads/turn-ledgers");
    fs::create_dir_all(&ledgers).unwrap();
    let path = ledgers.join(format!("{ONE}.json"));
    let body=jsjson::stringify(&json!({"sessionId":TWO,"turns":[],"instructionTargets":[],"completedTurns":0,"canonicalTurns":0})).unwrap();
    fs::write(&path, &body).unwrap();
    ThreadTranscriptStore::new(dir.path())
        .read_completion_ledger(ONE)
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), body);
    ThreadTranscriptStore::writable(dir.path())
        .read_completion_ledger(ONE)
        .unwrap();
    assert!(!path.exists());
    let moved = fs::read_dir(ledgers)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(moved.to_str().unwrap().contains(".worker-ledger-conflict-"));
    assert_eq!(fs::read_to_string(moved).unwrap(), body);
}
