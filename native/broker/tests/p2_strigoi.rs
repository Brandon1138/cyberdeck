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
type Tree = BTreeMap<String, (u32, Option<Vec<u8>>)>;
fn expected(root: &Path, entries: &Value) -> Tree {
    let mut files = Tree::new();
    for (name, row) in entries.as_object().unwrap() {
        let bytes = if let Some(body) = row["body"].as_str() {
            Some(body.replace("$ROOT", root.to_str().unwrap()).into_bytes())
        } else {
            row["base64"].as_str().map(|s| STANDARD.decode(s).unwrap())
        };
        files.insert(name.clone(), (row["mode"].as_u64().unwrap() as u32, bytes));
    }
    files
}
fn snapshot(root: &Path) -> Tree {
    fn walk(root: &Path, path: &Path, files: &mut Tree) {
        for entry in fs::read_dir(path).unwrap() {
            let file = entry.unwrap().path();
            let meta = fs::symlink_metadata(&file).unwrap();
            assert!(meta.is_dir() || meta.is_file());
            files.insert(
                file.strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned(),
                (
                    meta.permissions().mode() & 0o777,
                    meta.is_file().then(|| fs::read(&file).unwrap()),
                ),
            );
            if meta.is_dir() {
                walk(root, &file, files)
            }
        }
    }
    let mut files = Tree::new();
    walk(root, root, &mut files);
    files
}
fn compare(actual: &Tree, want: &Tree) {
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        want.keys().collect::<Vec<_>>()
    );
    for (name, (mode, body)) in want {
        assert_eq!(actual[name].0, *mode, "mode {name}");
        let got = &actual[name].1;
        if got != body {
            let show =
                |v: &Option<Vec<u8>>| v.as_ref().map(|b| String::from_utf8_lossy(b).into_owned());
            panic!(
                "bytes at {name}\nactual {:?}\nexpected {:?}",
                show(got),
                show(body)
            );
        }
    }
}
fn fixture(name: &str) -> Value {
    let body = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/oracles/p2-strigoi/{name}.json")),
    )
    .unwrap();
    jsjson::parse(&body).unwrap()
}
fn seed(root: &Path, entries: &Value) {
    for (name, (mode, body)) in expected(root, entries) {
        let file = root.join(name);
        if let Some(bytes) = body {
            fs::write(&file, bytes).unwrap()
        } else {
            fs::create_dir(&file).unwrap()
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
    }
}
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
                let proof = store.startup_evidence(|_| panic!("no active binding"));
                assert!(proof.error.is_some() && store.held());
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
                        .map(|s| s.replace(root.to_str().unwrap(), "$ROOT").into()),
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
        let want = if let Some(e) = step.get("error") {
            json!({"error":e})
        } else {
            json!({"result":step["result"]})
        };
        assert_eq!(
            jsjson::stringify(&actual).unwrap(),
            jsjson::stringify(&want).unwrap(),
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
    native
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
