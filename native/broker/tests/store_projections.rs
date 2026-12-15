use cyberdeck_broker::store::*;
use cyberdeck_broker::store::{coordination::*, transcript_lines::*};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

const WORKER: &str = "00000000-0000-4000-8000-000000000001";
const OTHER: &str = "00000000-0000-4000-8000-000000000002";
const RUN: &str = "00000000-0000-4000-8000-000000000004";
fn root() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/store/ts"
    ))
}
fn expected() -> Value {
    serde_json::from_slice(include_bytes!("fixtures/store/ts/expected.json")).unwrap()
}

#[test]
fn catalog_and_legacy_migration() -> Result<()> {
    let e = expected();
    let sessions = SessionStore::new(root()).load()?;
    assert_eq!(json!(sessions), e["sessions"]);
    #[derive(Default)]
    struct Port(Vec<Value>);
    impl LegacyWorkerCoordination for Port {
        fn get_subject(&self, _: &str) -> Option<&Value> {
            None
        }
        fn resolve_stable_controller(&mut self, _: &str, _: &Value) -> Result<Option<Value>> {
            Ok(Some(
                json!({"controllerId":"orchestrator:fleet","familyId":"orchestrator:fleet","scope":{"kind":"fleet","scopeId":"fleet"}}),
            ))
        }
        fn register_subject(&mut self, input: Value) -> Result<Value> {
            let code = if input.get("controller").is_some() {
                "ACQUIRED"
            } else {
                "ORPHANED"
            };
            self.0.push(input);
            Ok(json!({"idempotentReplay":false,"outcomes":[{"code":code}]}))
        }
    }
    let mut port = Port::default();
    let migration = migrate_legacy_worker_sessions(&sessions, &mut port)?;
    assert_eq!(
        json!({"registrations":port.0,"migration":migration}),
        e["migration"]
    );
    Ok(())
}

#[test]
fn preferences_detaches_and_bindings() -> Result<()> {
    let e = expected();
    let prefs = FleetPreferenceStore::new(root()).load()?;
    assert_eq!(json!(prefs), e["fleet"]);
    assert_eq!(prefs.list_projects(), vec!["/work"]);
    assert_eq!(json!(FleetDetachStore::new(root()).load()?), e["detaches"]);
    let mut bindings = OrchestratorStore::new(root());
    assert_eq!(bindings.resident_state()?, e["resident"]["state"]);
    assert_eq!(json!(bindings.retention_pins()?), e["resident"]["pins"]);
    assert_eq!(json!(bindings.list()?), e["bindings"]);
    for binding in e["bindings"].as_array().unwrap() {
        assert_eq!(
            bindings.get(binding["key"].as_str().unwrap())?.as_ref(),
            Some(binding)
        );
        assert_eq!(
            bindings
                .find_by_session_id(binding["sessionId"].as_str().unwrap())?
                .as_ref(),
            Some(binding)
        );
    }
    Ok(())
}

#[test]
fn mailbox_and_semantic_segments() -> Result<()> {
    let e = expected();
    let mut mailbox = InstructionStore::new(root());
    assert_eq!(json!(mailbox.list(None)?), e["instructions"]["all"]);
    assert_eq!(
        json!(mailbox.list_unsettled()?),
        e["instructions"]["unsettled"]
    );
    assert_eq!(
        json!(mailbox.list(Some(OTHER))?),
        e["instructions"]["byTarget"]
    );
    let mut threads = ThreadTranscriptStore::new(root());
    assert_eq!(threads.changes(0, 500)?, e["threads"]["all"]);
    assert_eq!(threads.read(WORKER, 1, 3)?, e["threads"]["page"]);
    assert_eq!(
        WorkerLedgerStore::new(root()).read(WORKER)?.unwrap(),
        e["threads"]["stored"]
    );
    let ledger = threads.read_completion_ledger(WORKER)?;
    assert_eq!(ledger, e["threads"]["ledger"]);
    assert_eq!(
        indexed_instruction_receipt(&mailbox.list(None)?[0], &ledger).unwrap(),
        e["threads"]["receipt"]
    );
    assert_eq!(threads.read_completion_ledger(OTHER)?["turns"], json!([]));
    Ok(())
}
#[test]
fn coordination_leases_and_evidence() -> Result<()> {
    let e = expected();
    assert_eq!(json!(LeaseStore::new(root()).load()?), e["leases"]);
    let temp = tempfile::tempdir()?;
    let store = WorkerCoordinationStore::new(temp.path());
    fs::create_dir(temp.path().join("orchestration"))?;
    fs::copy(WorkerCoordinationStore::new(root()).path, &store.path)?;
    assert_eq!(json!(store.load()?), e["coordination"]);
    let evidence = store.read_evidence()?;
    assert!(evidence.has_ownership(&HashSet::from([WORKER.to_owned()]), "orchestrator:fleet"));
    assert_eq!(
        evidence.select(&HashSet::new(), &HashSet::new(), Some("orchestrator:fleet")),
        e["evidence"]
    );
    Ok(())
}
#[test]
fn notifications_replacement_capacity_selective_ack_and_prefix() -> Result<()> {
    let e = expected();
    let store = OrchestratorNotificationStore::load(root())?;
    assert_eq!(store.controllers(), ["full", "inbox"]);
    for id in store.controllers() {
        assert_eq!(
            json!({
                "pending":store.list_pending(id,0,500,None,None),
                "count":store.pending_count(id),"state":store.notice_state(id),"policy":store.policy(id),
                "dropped":store.dropped(id),"filtered":store.list_pending(id,2,20,None,Some(&["critical"]))
            }),
            e["inboxes"][id]
        );
    }
    assert_eq!(store.boundary.tail_bytes, 8);
    Ok(())
}

#[test]
fn activity_segments_retirement_and_capture_chain() -> Result<()> {
    let e = expected();
    let mut store = AgentActivityStore::open_with_cap(&root().join("activity"), 65536)?;
    assert_eq!(json!(store.read(RUN, 0, 100)?), e["activity"]["run"]);
    assert_eq!(
        json!(store.read_session(WORKER, 4, 5)?),
        e["activity"]["session"]
    );
    assert_eq!(store.health()?, e["activity"]["health"]);
    assert_eq!(store.restore_projection()?, e["activity"]["projection"]);
    let mut event = e["activity"]["run"][2].clone();
    assert_eq!(store.source_status(&event)?, Some("retained"));
    event["outcome"] = "failed".into();
    assert_eq!(
        store.source_status(&event).unwrap_err().code(),
        "ACTIVITY_ATTRIBUTION_CONFLICT"
    );
    Ok(())
}

#[test]
fn native_frames() -> Result<()> {
    let e = expected();
    let mut stops = ClaudeTurnStops::default();
    for (i, f) in e["frames"].as_array().unwrap().iter().enumerate() {
        let line = f["line"].as_str().unwrap();
        let now = "2026-12-15T00:00:00.000Z";
        let turns = parse_codex_turn(line, now)
            .or_else(|| parse_codex_abort(line, i as u64, now))
            .map(|v| vec![v])
            .unwrap_or_else(|| stops.observe(line, now));
        assert_eq!(json!(turns), f["completed"]);
        assert_eq!(
            json!(parse_native_activity(
                f["provider"].as_str().unwrap(),
                line,
                i as u64,
                &turns
            )),
            f["activity"]
        );
    }
    Ok(())
}

#[test]
fn broker_event_bytes_match_ts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let journal = Journal::new(tmp.path());
    let events = root().join("events.jsonl");
    complete_jsonl_lines(&events, |line, _| {
        journal.append(&serde_json::from_str(line)?)
    })?;
    assert_eq!(fs::read(journal.path)?, fs::read(events)?);
    Ok(())
}

#[test]
fn append_helpers_preserve_exact_ts_envelopes_and_utf8() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for (name, lease) in [
        ("control-plane/leases.jsonl", true),
        ("ui/fleet-detaches.jsonl", false),
    ] {
        let source = root().join(name);
        let boundary = complete_jsonl_lines(&source, |line, _| {
            let mut row: Value = serde_json::from_str(line)?;
            // Reverse the input fields to exercise the normalization order.
            let map = row.as_object_mut().unwrap();
            let first = map.shift_remove("recordType").unwrap();
            map.insert("recordType".into(), first);
            if lease {
                LeaseStore::new(tmp.path()).append(&row)
            } else {
                FleetDetachStore::new(tmp.path()).append(&row)
            }
        })?;
        assert!(boundary.tail_bytes > 0);
        assert_eq!(
            fs::read(tmp.path().join(name))?,
            &fs::read(source)?[..boundary.committed_bytes as usize]
        );
    }
    Ok(())
}

#[test]
fn bound_provider_reads_and_telemetry() -> Result<()> {
    let e = expected();
    let mut store = ThreadTranscriptStore::new(root());
    let sources = NativeSources::new(root(), Path::new("/recorded"), &root().join("samples"))?;
    for provider in ["codex", "claude"] {
        let sample = &e["native"][provider];
        let input = json!({"provider":provider, "sessionId":sample["sessionId"],
            "cwd":sample["cwd"],"codexMarkerRequired":true});
        let binding = store.resolve_native(&sources, &input)?;
        assert_eq!(binding.native_session_id, sample["nativeSessionId"]);
        assert_eq!(
            binding.path,
            root().join("samples").join(format!("{provider}.jsonl"))
        );
        let mut reader = NativeTranscriptReader::new(binding);
        for _ in 0..2 {
            store.refresh_native(&mut reader, "2026-12-15T00:00:00.000Z")?;
            let observed = reader.observe_provider_turns()?;
            assert_eq!(json!(reader.read_transcript_messages()), sample["messages"]);
            assert_eq!(
                reader.read_observed_model().as_ref(),
                Some(&sample["model"])
            );
            assert_eq!(
                reader.read_provider_budget_telemetry(true),
                sample["weekly"]
            );
            assert_eq!(
                reader.read_provider_budget_telemetry(false),
                sample["session"]
            );
            assert_eq!(observed["turns"], sample["turns"]);
            assert_eq!(observed["activity"], sample["activity"]);
            assert_eq!(observed["evidence"], sample["evidence"]);
        }
    }
    Ok(())
}
