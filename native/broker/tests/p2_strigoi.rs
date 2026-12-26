//! Differential proof using tests/oracles/p2-strigoi/generate.ts. Artifact
//! descriptors contain absolute paths, so expand only the oracle's root token.
use base64::{Engine, engine::general_purpose::STANDARD};
use cyberdeck_broker::{
    jsjson,
    methods::strigoi::{Control, Offline},
    store::{
        self,
        strigoi::{Environment, StrigoiStore, Turn},
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
const ACTOR: &str = "10000000-0000-4000-8000-000000000001";
const OTHER: &str = "10000000-0000-4000-8000-000000000002";
const DIR: &str = "orchestration/strigoi";
struct Fixed(AtomicUsize);
impl Environment for Fixed {
    fn preparation_ms(&self, _: std::time::Instant) -> f64 {
        0.0
    }
    fn now(&self) -> String {
        "2026-12-15T00:00:00.123Z".into()
    }
    fn uuid(&self) -> String {
        let n = self.0.fetch_add(1, Ordering::Relaxed) + 101;
        format!("10000000-0000-4000-8000-{n:012}")
    }
}
#[path = "oracles/p2-strigoi/tree.rs"]
mod tree;
use tree::*;
fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}
fn store_outcome(result: store::Result<Value>) -> Value {
    match result {
        Ok(v) => json!({"result":v}),
        Err(e) => json!({"error":{"code":e.code(),"message":e.to_string()}}),
    }
}
fn run(name: &str) {
    let input = fixture(name);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    seed(root, &input["before"]);
    let env = Arc::new(Fixed(AtomicUsize::new(0)));
    let store = StrigoiStore::with_environment(root, env.clone());
    let control = Control::new(root, env, Arc::new(Offline));
    for (i, step) in input["steps"].as_array().unwrap().iter().enumerate() {
        let method = step["method"].as_str().unwrap();
        let p = &step["params"];
        let before = (step["unchanged"] == true).then(|| snapshot(root));
        let actual = match method {
            "observe" | "demand" => {
                let who = json!({"sessionId":ACTOR,"incarnation":1,"generation":3});
                if method == "observe" {
                    store_outcome(store.observe_turn(p["id"].as_str().unwrap(), &who))
                } else {
                    store_outcome(
                        store
                            .demand_evidence(
                                &who,
                                "orchestrator:resident:strigoi",
                                p["workers"].as_array().unwrap(),
                                |_| Ok(2),
                            )
                            .map(|ids| json!(ids)),
                    )
                }
            }
            "startup" => {
                let proof = store.startup_evidence(|_| "orchestrator:resident:strigoi".into());
                assert_eq!(proof.error.is_some(), store.held());
                if !store.held() {
                    assert!(proof.protected_session_ids.contains(ACTOR));
                }
                json!({"result":proof.skip_destructive_retention})
            }
            "prompt" => {
                let packet = store.read().unwrap();
                let who = json!({"sessionId":ACTOR,"incarnation":1,"generation":3});
                let kind = if p["kind"] == "adoption" {
                    Turn::Adoption
                } else {
                    Turn::Checkpoint
                };
                store_outcome(
                    store
                        .turn_prompt(kind, &who, Some(&packet["latestPacket"]), None)
                        .map(Value::from),
                )
            }
            "cas" => store_outcome(store.compare_and_swap(
                p["expected"].as_u64().unwrap(),
                p["id"].as_str().unwrap(),
                &p["next"],
            )),
            "capture" => store_outcome(
                store
                    .capture(
                        p["kind"].as_str().unwrap(),
                        p["id"].as_str().unwrap(),
                        &p["value"],
                        &strings(&p["ids"]),
                    )
                    .map(|_| Value::Null),
            ),
            "retain" => store_outcome(store.retain(&strings(&p["ids"])).map(|_| Value::Null)),
            "delete" => store_outcome(store.with_deletion(OTHER, || Ok(()), || Ok(Value::Null))),
            _ => match control.execute(method, p) {
                Ok(result) => json!({"result":result}),
                Err(e) => json!({"error":{"code":e.code,"message":e.message}}),
            },
        };
        let want = if method == "agent.strigoi.checkpoint"
            && step["error"]
                == json!({"code":"INTERNAL_ERROR","message":"STRIGOI_MUTATION_CONFLICT"})
        {
            // Deliberate native RPC refinement of this specific TS error:
            // distinguish reuse from a retryable unknown publication.
            json!({"error":{"code":"STRIGOI_MUTATION_CONFLICT","message":"STRIGOI_MUTATION_CONFLICT"}})
        } else if let Some(e) = step.get("error") {
            json!({"error":e})
        } else {
            json!({"result":step["result"]})
        };
        assert_eq!(
            jsjson::stringify(&actual).unwrap(),
            jsjson::stringify(&want)
                .unwrap()
                .replace("$ROOT", root.to_str().unwrap()),
            "{name} step {i} {method}"
        );
        if let Some(old) = before {
            compare(&snapshot(root), &old)
        }
    }
    compare(&snapshot(root), &expected(root, &input["after"]));
    if name == "continuity" {
        let reopened = StrigoiStore::new(root);
        assert_eq!(reopened.sources().unwrap().len(), 6);
        assert_eq!(reopened.archived_turn_events(ACTOR).unwrap().len(), 1);
        assert_eq!(reopened.read().unwrap()["revision"], 4);
        compare(&snapshot(root), &expected(root, &input["after"]));
    }
}
macro_rules! oracle {
    ($($case:ident),+) => {$(#[test] fn $case(){run(stringify!($case));})+};
}
oracle!(
    startup,
    inventory,
    invalid,
    desired,
    operator,
    agent,
    continuity,
    torn,
    cas,
    safety,
    resume,
    legacy,
    cutover,
    barriers,
    gates,
    observations,
    native,
    legacy_time,
    legacy_alias,
    legacy_link,
    legacy_uuid,
    run_time,
    run_leap,
    run_invalid,
    bad_retained,
    bad_deleting,
    bad_archive,
    bad_coordination,
    bad_instruction,
    instruction_syntax,
    changed_instruction,
    bad_binding,
    bad_catalog,
    source_directory,
    safety_directory,
    source_loop,
    active_startup,
    pending_startup,
    ordinals
);

#[test]
fn chain_confirms_ambiguous_suffix_but_refuses_torn_or_truncated_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let store = StrigoiStore::new(root);
    let dir = root.join(DIR);
    let head = dir.join("sources.jsonl.head");
    let log = dir.join("sources.jsonl");
    let capture = |id: &str| store.capture("artifact", id, &json!("test"), &[ACTOR.into()]);
    capture("A").unwrap();
    let old = fs::read(&head).unwrap();
    let prefix = fs::read(&log).unwrap();
    capture("B").unwrap();
    let new = fs::read(&head).unwrap();
    fs::write(&head, &old).unwrap();
    assert_eq!(store.sources().unwrap().len(), 2);
    capture("B").unwrap();
    assert_eq!(fs::read(&head).unwrap(), new);
    let mut body = fs::read(&log).unwrap();
    body.extend_from_slice(b"{");
    fs::write(&log, body).unwrap();
    let before = snapshot(root);
    assert_eq!(capture("C").unwrap_err().code(), "STRIGOI_CORRUPT_PINS");
    compare(&snapshot(root), &before);
    fs::write(&log, prefix).unwrap();
    assert_eq!(store.sources().unwrap_err().code(), "STRIGOI_CORRUPT_PINS");
    fs::remove_file(&log).unwrap();
    assert_eq!(
        store.sources().unwrap_err().code(),
        "STRIGOI_MISSING_PIN_INDEX"
    );
}

#[test]
fn canonical_alias_serializes_competing_mutations_and_preserves_prior_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    fs::create_dir(&real).unwrap();
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let start = Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let store = StrigoiStore::new(if i % 2 == 0 { &real } else { &alias });
            let start = start.clone();
            let mut state = store.read().unwrap();
            state["revision"] = 1.into();
            let id = format!("race-{i}");
            std::thread::spawn(move || {
                start.wait();
                (id.clone(), store.compare_and_swap(0, &id, &state))
            })
        })
        .collect();
    let mut winners = Vec::new();
    for h in handles {
        let (id, r) = h.join().unwrap();
        match r {
            Ok(state) => winners.push((id, state)),
            Err(e) => assert_eq!(e.code(), "STRIGOI_REVISION_CONFLICT"),
        }
    }
    assert_eq!(winners.len(), 1);
    let (id, state) = winners.pop().unwrap();
    let reopened = StrigoiStore::new(&real);
    let mut next = state.clone();
    next["revision"] = 2.into();
    next["desired"] = "suspended".into();
    reopened.compare_and_swap(1, "after", &next).unwrap();
    let before = snapshot(&real);
    assert_eq!(reopened.compare_and_swap(0, &id, &state).unwrap(), state);
    assert_eq!(reopened.read().unwrap(), next);
    compare(&snapshot(&real), &before);
}

#[test]
fn multi_page_original_splits_only_at_utf8_boundaries_and_detects_tampering() {
    let temp = tempfile::tempdir().unwrap();
    let store = StrigoiStore::new(temp.path());
    let text = format!("{}🚗{}界", "A".repeat(32767), "B".repeat(32763));
    let mut parts = store
        .copy_source("turn", "example", "v1", &text, &[ACTOR.into()])
        .unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(store.original(&mut parts).unwrap(), text);
    let identity = json!({"sessionId":ACTOR,"incarnation":1,"generation":1});
    let reference = store
        .write_packet(&identity, "three pages", &parts)
        .unwrap();
    let mut combined = String::new();
    store
        .visit_packet(&reference, |packet, rows| {
            assert_eq!(packet["inventoryPages"], 3);
            combined.push_str(rows[0]["text"].as_str().unwrap());
            Ok(())
        })
        .unwrap();
    assert_eq!(combined, text);
    let digest = parts[0]["copy"]["sha256"].as_str().unwrap();
    fs::write(
        temp.path().join("artifacts/sha256").join(digest),
        vec![b'C'; 32767],
    )
    .unwrap();
    assert_eq!(
        store
            .visit_packet(&reference, |_, _| Ok(()))
            .unwrap_err()
            .code(),
        "ARTIFACT_CORRUPT"
    );
}

#[test]
fn pending_deletion_fences_new_pins_across_failed_commit_and_restart() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let store = StrigoiStore::new(root);
    let failure = store.with_deletion(
        ACTOR,
        || Ok(()),
        || {
            assert_eq!(
                store.retain(&[ACTOR.into()]).unwrap_err().to_string(),
                "STRIGOI_EVIDENCE_DELETING"
            );
            Err::<(), _>(store::StoreError::Invalid("INJECTED"))
        },
    );
    assert_eq!(failure.unwrap_err().code(), "INJECTED");
    drop(store);
    let reopened = StrigoiStore::new(root);
    let mut state = reopened.read().unwrap();
    state["revision"] = 1.into();
    state["retainedSessionIds"] = json!([ACTOR]);
    let before = snapshot(root);
    assert_eq!(
        reopened
            .compare_and_swap(0, "blocked", &state)
            .unwrap_err()
            .to_string(),
        "STRIGOI_EVIDENCE_DELETING"
    );
    assert_eq!(
        reopened
            .capture("turn", "x", &json!("x"), &[ACTOR.into()])
            .unwrap_err()
            .to_string(),
        "STRIGOI_EVIDENCE_DELETING"
    );
    assert!(
        reopened
            .reconcile_deletions(&Default::default(), || Err(store::StoreError::Invalid(
                "NO_SYNC"
            )))
            .is_err()
    );
    compare(&snapshot(root), &before);
    reopened
        .reconcile_deletions(&Default::default(), || Ok(()))
        .unwrap();
    assert_eq!(
        reopened.evidence_safety().unwrap()["deletions"][0]["phase"],
        "complete"
    );
    fs::remove_file(root.join(DIR).join("evidence-safety.json")).unwrap();
    assert_eq!(
        reopened.evidence_safety().unwrap_err().to_string(),
        "STRIGOI_EVIDENCE_SAFETY_MISSING"
    );
}

#[test]
fn strict_records_reject_unhashed_changes_and_ordinary_session_collision() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    seed(root, &fixture("agent")["before"]);
    let store = StrigoiStore::new(root);
    let log = root.join(DIR).join("records.jsonl");
    let original = fs::read_to_string(&log).unwrap();
    let mut row = jsjson::parse(&original).unwrap();
    let mut ordinary = row["state"]["activeBinding"].clone();
    ordinary["kind"] = "primary".into();
    ordinary["key"] = "fleet".into();
    ordinary.as_object_mut().unwrap().shift_remove("resident");
    let legacy = root.join("orchestration/bindings.jsonl");
    fs::write(
        &legacy,
        format!("{}\n", jsjson::stringify(&ordinary).unwrap()),
    )
    .unwrap();
    assert_eq!(store.read().unwrap_err().code(), "STRIGOI_SESSION_CONFLICT");
    fs::remove_file(legacy).unwrap();
    store.read().unwrap();
    row["extra"] = json!(true);
    fs::write(&log, format!("{}\n", jsjson::stringify(&row).unwrap())).unwrap();
    assert_eq!(
        store.read().unwrap_err().to_string(),
        "Invalid resident journal"
    );
    fs::write(&log, original.replace("enabled", "disable")).unwrap();
    assert_eq!(store.read().unwrap_err().code(), "STRIGOI_CORRUPT_STATE");
}

#[test]
fn archived_native_copy_only_covers_a_positively_missing_original() {
    struct Missing;
    impl Environment for Missing {
        fn capture_native(&self, _: &StrigoiStore, _: &Value) -> store::Result<()> {
            Err(store::StoreError::Invalid("NATIVE_SOURCE_MISSING"))
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    seed(root, &fixture("agent")["before"]);
    let dir = root.join("threads/codex-conversations");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{ACTOR}.json")), "{}").unwrap();
    let offline = StrigoiStore::new(root);
    let absent = StrigoiStore::with_environment(root, Arc::new(Missing));
    let unavailable = "STRIGOI_NATIVE_SOURCE_UNAVAILABLE";
    assert_eq!(
        absent.capture_sources(None).unwrap_err().to_string(),
        unavailable
    );
    offline.hold_evidence("unavailable", true).unwrap();
    offline
        .record_native(ACTOR, "msg", &json!({"text":"original"}), None)
        .unwrap();
    let state = offline.read().unwrap();
    assert_eq!(
        offline
            .verify_continuity(&state, None)
            .unwrap_err()
            .to_string(),
        unavailable
    );
    assert!(offline.held());
    assert!(
        absent
            .verify_continuity(&state, None)
            .unwrap()
            .contains(ACTOR)
    );
    assert!(!offline.held());
}

#[test]
fn held_writes_protect_unrelated_sessions_without_requiring_their_provider_history() {
    struct Absent;
    impl Environment for Absent {
        fn capture_native(&self, _: &StrigoiStore, session: &Value) -> store::Result<()> {
            if session["id"] == OTHER {
                return Err(store::StoreError::Invalid("NATIVE_SOURCE_MISSING"));
            }
            Ok(())
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed(root, &fixture("agent")["before"]);
    let catalog = root.join("sessions/catalog.jsonl");
    let actor = fs::read_to_string(&catalog).unwrap();
    let mut other = jsjson::parse(actor.trim()).unwrap();
    other["record"]["id"] = OTHER.into();
    other["eventId"] = uuid::Uuid::new_v4().to_string().into();
    fs::write(
        catalog,
        format!("{actor}{}\n", jsjson::stringify(&other).unwrap()),
    )
    .unwrap();
    let store = StrigoiStore::with_environment(root, Arc::new(Absent));
    store.hold_evidence("unavailable", true).unwrap();
    store
        .with_references(&[OTHER.into()], None, || Ok(()))
        .unwrap();
    // An earlier held replay may already have copied a standalone record.
    store
        .capture(
            "turn",
            "thread:unrelated",
            &json!({"text":"old"}),
            &[OTHER.into()],
        )
        .unwrap();
    let state = store.read().unwrap();
    let protected = store.verify_continuity(&state, None).unwrap();
    assert!(protected.contains(OTHER));
    assert!(
        store
            .sources()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "thread:unrelated")
    );
    // A real link, even through an intermediate actor, makes the original mandatory.
    let middle = uuid::Uuid::new_v4().to_string();
    store
        .capture(
            "instruction",
            "second",
            &json!({"text":"b"}),
            &[middle.clone(), OTHER.into()],
        )
        .unwrap();
    store
        .capture(
            "instruction",
            "first",
            &json!({"text":"a"}),
            &[ACTOR.into(), middle],
        )
        .unwrap();
    assert_eq!(
        store
            .verify_continuity(&state, None)
            .unwrap_err()
            .to_string(),
        "STRIGOI_NATIVE_SOURCE_UNAVAILABLE"
    );
}
