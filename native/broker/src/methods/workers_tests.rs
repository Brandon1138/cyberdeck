use super::*;
use crate::runtime::contract::WorkerBudgetObservation;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::atomic::{AtomicU64, Ordering},
};
const GOLDEN: &[u8] = include_bytes!("../../tests/oracles/rt-agents/journal.jsonl");
const FIXTURE: &str = include_str!("../../tests/oracles/rt-agents/expected.json");

#[derive(Default)]
struct Clock {
    ids: AtomicU64,
    seconds: AtomicU64,
}
impl Hooks for Arc<Clock> {
    fn now(&self) -> String {
        format!(
            "2026-12-16T00:00:{:02}.000Z",
            self.seconds.load(Ordering::Relaxed)
        )
    }
    fn id(&self) -> String {
        format!(
            "00000000-0000-4000-8000-{:012}",
            self.ids.fetch_add(1, Ordering::Relaxed) + 1
        )
    }
    fn token(&self) -> String {
        format!("fake-fixture-token-{}", "1".repeat(32))
    }
}

#[test]
fn runtime_launch_checkpoint_and_threshold_bytes() {
    let root = tempfile::tempdir().unwrap();
    let clock = Arc::new(Clock::default());
    let mut service = Service::startup(root.path());
    service.hooks = Box::new(clock.clone());
    let f = jsjson::parse(FIXTURE).unwrap();
    let r = &f["record"];
    let b = &f["binding"];
    let id = text(&r["id"]);
    service.shared.bindings.lock().put(b).unwrap();
    launch_with(&service, r, b, Some(&f["declaration"])).unwrap();
    let p = json!({"workerId":id,"actorSessionId":b["sessionId"],"mode":"decision-gate","focus":"results"});
    service
        .run(vec![Arc::new(r.clone())], |cx| {
            let first = cx.checkpoint(&p, None, "fixture")?;
            let again = cx.checkpoint(&p, None, "fixture")?;
            assert_eq!(first["checkpoint"], again["checkpoint"]);
            assert_eq!(again["replay"], true);
            let mut changed = p.clone();
            changed["focus"] = "different".into();
            assert_eq!(
                cx.checkpoint(&changed, None, "fixture").unwrap_err().code,
                "CHECKPOINT_IDENTITY_COLLISION"
            );
            for (sec, soft) in [(8, true), (10, false)] {
                clock.seconds.store(sec, Ordering::Relaxed);
                let runtime = WorkerBudgetObservation {
                    generation: 1,
                    canonical_turns: 0,
                    token_count: None,
                };
                let observe = cx.observe_budget(id, runtime, &Value::Null)?;
                assert_eq!(
                    observe["enforcement"]["state"],
                    if soft { "soft-pending" } else { "hard-reached" }
                );
                cx.advance(id, 1, soft)?;
            }
            Ok(Value::Null)
        })
        .unwrap();
    let mut nudges = vec![];
    for usage in array(&f["usage"]) {
        let mut record = r.clone();
        extend(&mut record, usage, &["id", "createdAt"]);
        let id = text(&record["id"]);
        launch_with(&service, &record, b, Some(&usage["budget"])).unwrap();
        for sample in array(&usage["inputs"]) {
            clock.seconds.store(num(&sample["sec"]), Ordering::Relaxed);
            let runtime = WorkerBudgetObservation {
                generation: num(&sample["runtime"]["generation"]),
                canonical_turns: 0,
                token_count: sample["runtime"]["tokenCount"].as_u64(),
            };
            service
                .run(vec![], |cx| {
                    let updated = cx.observe_budget(id, runtime, &sample["telemetry"])?;
                    if updated["enforcement"]["state"] == "soft-pending" {
                        nudges.push(budget::stable_uuid(&format!("worker-budget:soft:{id}:1")));
                        cx.advance(id, 1, true)?;
                    }
                    Ok(Value::Null)
                })
                .unwrap();
        }
    }
    assert_eq!(json!(nudges), f["nudges"]);
    launch_with(&service, &f["failed"], b, None).unwrap();
    failed_with(&service, text(&f["failed"]["id"]), &"x".repeat(1100)).unwrap();
    let path = root
        .path()
        .join("orchestration/worker-coordination-v1.jsonl");
    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    if bytes != GOLDEN {
        let at = bytes
            .iter()
            .zip(GOLDEN)
            .position(|(a, b)| a != b)
            .unwrap_or(bytes.len().min(GOLDEN.len()));
        let context = |b: &[u8]| {
            String::from_utf8_lossy(&b[at.saturating_sub(70)..(at + 150).min(b.len())]).to_string()
        };
        panic!(
            "journal byte {at}, Rust {} TS {}",
            context(&bytes),
            context(GOLDEN)
        );
    }
}

fn stopped_history(id: &str, exit_code: i32) -> (Value, Vec<Value>) {
    let at = "2026-12-16T00:00:02.000Z";
    let event = |cursor: u64, kind: &str, source: &str, data: Value| {
        json!({
            "id":format!("20000000-0000-4000-8000-{cursor:012}"),
            "sessionId":id, "cursor":cursor, "occurredAt":at, "kind":kind,
            "source":source, "text":"test", "data":data
        })
    };
    let mut history = vec![
        event(1, "prompt", "human", json!({"initial":true})),
        event(
            2,
            "lifecycle",
            "broker",
            json!({"provider":"claude","executionState":"active"}),
        ),
        event(
            3,
            "turn",
            "provider",
            json!({"turnNumber":1,"transport":"provider-native",
            "semanticTurnId":"claude:test","semantic":true,"provider":"claude","providerOccurredAt":at}),
        ),
    ];
    if exit_code == 143 {
        history.push(event(
            4,
            "lifecycle",
            "broker",
            json!({"provider":"claude","completionTarget":1}),
        ));
    }
    history.push(event(
        5,
        "lifecycle",
        "broker",
        json!({"phase":"requested"}),
    ));
    history.push(event(
        6,
        "lifecycle",
        "broker",
        json!({"exitCode":exit_code,"signal":0}),
    ));
    let ledger = json!({"sessionId":id,"completedTurns":1,"canonicalTurns":1,"turns":[history[2]],
        "instructionTargets":[],"lastNativeTurn":history[2],"providerOccurredThrough":at});
    (ledger, history)
}

#[test]
fn stopped_worker_recovery_rejects_lost_or_ambiguous_evidence() {
    let row = json!({"id":"22222222-2222-4222-8222-222222222222","provider":"claude","exitCode":0});
    let (ledger, events) = stopped_history(text(&row["id"]), 0);
    let accepts = |l: &Value, e: &[Value]| recovery::retained_first_reply(&row, l, e);
    assert!(accepts(&ledger, &events));
    for path in [
        "/turns/0/id",
        "/turns/0/sessionId",
        "/turns/0/data/turnNumber",
        "/completedTurns",
        "/canonicalTurns",
        "/instructionTargets",
    ] {
        let mut bad = ledger.clone();
        *bad.pointer_mut(path).unwrap() = Value::Null;
        assert!(!accepts(&bad, &events), "{path}");
    }
    let mut follow_up = ledger.clone();
    follow_up["instructionTargets"] = json!([{"expectedTurn":2}]);
    assert!(!accepts(&follow_up, &events));
    for index in 0..events.len() {
        let mut truncated = events.clone();
        truncated.remove(index);
        assert!(!accepts(&ledger, &truncated), "missing record {index}");
    }
    let mut cancelled = ledger.clone();
    let mut turns = events.clone();
    cancelled["turns"][0]["data"]["outcome"] = "cancelled".into();
    turns[2]["data"]["outcome"] = "cancelled".into();
    assert!(!accepts(&cancelled, &turns));
    for (index, field, value) in [
        (2, "text", json!("  ")),
        (2, "source", json!("terminal")),
        (3, "data", json!({"phase":"unknown"})),
        (4, "data", json!({"exitCode":1})),
    ] {
        let mut changed = events.clone();
        changed[index][field] = value;
        assert!(!accepts(&ledger, &changed), "{field}");
    }
    let mut later = events.clone();
    later.push(events[0].clone());
    assert!(!accepts(&ledger, &later));
}

#[test]
fn stopped_worker_recovery_requires_exact_retained_completion() {
    for attention in ["done", "stopped"] {
        for exit_code in [0, 143] {
            assert_stopped_worker_recovery(exit_code, attention);
        }
    }
}

fn assert_stopped_worker_recovery(exit_code: i32, attention: &str) {
    let root = tempfile::tempdir().unwrap();
    let clock = Arc::new(Clock::default());
    let mut service = Service::startup(root.path());
    service.hooks = Box::new(clock.clone());
    let f = jsjson::parse(FIXTURE).unwrap();
    let mut r = f["record"].clone();
    let mut b = f["binding"].clone();
    b["kind"] = "resident".into();
    let id = text(&r["id"]).to_owned();
    r["generation"] = 1.into();
    r["role"] = "worker".into();
    launch_with(&service, &r, &b, None).unwrap();
    let prior = service
        .run(vec![], |cx| Ok(cx.subject(&id).unwrap()))
        .unwrap();
    service.local.lock().credentials.clear();
    clock.seconds.store(31, Ordering::Relaxed);
    r["executionState"] = "cancelled".into();
    r["attentionState"] = attention.into();
    let journal = root
        .path()
        .join("orchestration/worker-coordination-v1.jsonl");
    let recover = |row: &Value, snapshot: &Value| {
        service
            .run(vec![Arc::new(row.clone())], |cx| {
                cx.recover_member(&b, snapshot, &|| Ok(()))
            })
            .unwrap()
    };
    let before = fs::read(&journal).unwrap();
    let (ledger, history) = stopped_history(&id, exit_code);
    let dir = root.path().join("threads/turn-ledgers");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{id}.json")),
        jsjson::stringify(&ledger).unwrap(),
    )
    .unwrap();
    let events = history
        .iter()
        .map(|e| jsjson::stringify(e).unwrap() + "\n")
        .collect::<String>();
    fs::write(
        root.path().join("threads/semantic-transcript.jsonl"),
        events,
    )
    .unwrap();
    r["exitCode"] = exit_code.into();
    let stopped = recover(&r, &prior);
    assert!(stopped.is_null(), "expected no unfinished work: {stopped}");
    assert!(recover(&r, &prior).is_null());
    for (field, value) in [
        ("executionState", json!("exited")),
        ("attentionState", json!("interrupted")),
        ("attentionState", json!("stopping")),
        ("attentionState", json!("needs-input")),
        ("generation", json!(2)),
        ("exitCode", json!(-1)),
        ("exitCode", json!(null)),
    ] {
        let mut uncertain = r.clone();
        uncertain[field] = value;
        assert_eq!(
            recover(&uncertain, &prior)["code"],
            "worker-interrupted",
            "{field}"
        );
    }
    let mut newer = prior.clone();
    newer["lease"]["version"] = 999.into();
    assert_eq!(recover(&r, &newer)["code"], "worker-ownership-changed");
    assert_eq!(fs::read(journal).unwrap(), before);
    assert!(service.local.lock().credentials.is_empty());
}

#[test]
fn sealed_recovery_fences_stale_effects_and_keeps_tokens_ephemeral() {
    let root = tempfile::tempdir().unwrap();
    let clock = Arc::new(Clock::default());
    let mut service = Service::startup(root.path());
    service.hooks = Box::new(clock.clone());
    let f = jsjson::parse(FIXTURE).unwrap();
    let r = &f["record"];
    let b = &f["binding"];
    let id = text(&r["id"]);
    let owner = controller(b);
    let cid = text(&owner["controllerId"]);
    launch_with(&service, r, b, None).unwrap();
    let path = root
        .path()
        .join("orchestration/worker-coordination-v1.jsonl");
    let prior = service
        .run(vec![], |cx| Ok(cx.subject(id).unwrap()))
        .unwrap();
    service.local.lock().credentials.clear();
    let records = vec![Arc::new(r.clone())];
    let held = service
        .run(records.clone(), |cx| {
            cx.recover_member(b, &prior, &|| Ok(()))
        })
        .unwrap();
    assert_eq!(held["code"], "worker-custody-unavailable");
    clock.seconds.store(31, Ordering::Relaxed);
    let before = fs::read(&path).unwrap();
    let stale = service
        .run(records.clone(), |cx| {
            cx.recover_member(b, &prior, &|| Err(internal("stale")))
        })
        .unwrap_err();
    assert_eq!(stale.message, "stale");
    assert_eq!(fs::read(&path).unwrap(), before);
    service
        .run(records, |cx| {
            let hold = cx.recover_member(b, &prior, &|| Ok(()))?;
            assert!(hold.is_null(), "{hold}");
            assert_eq!(cx.credential(cid, id).unwrap().version, 2);
            Ok(Value::Null)
        })
        .unwrap();
    let bytes = fs::read(&path).unwrap();
    let appended = std::str::from_utf8(&bytes[before.len()..]).unwrap();
    assert!(appended.contains("strigoi:adopt:"));
    assert!(!appended.contains("leaseToken") && !appended.contains("fake-fixture-token"));
}

#[test]
fn live_resident_observation_preserves_current_custody_only() {
    let root = tempfile::tempdir().unwrap();
    let clock = Arc::new(Clock::default());
    let mut service = Service::startup(root.path());
    service.hooks = Box::new(clock.clone());
    let f = jsjson::parse(FIXTURE).unwrap();
    let mut b = f["binding"].clone();
    b["kind"] = "resident".into();
    let c = controller(&b);
    let cid = text(&c["controllerId"]);
    let worker = text(&f["record"]["id"]);
    let row = Arc::new(json!({"id":b["sessionId"],"generation":2,"exitCode":null}));
    let active = json!({"activeBinding":b,"activeGeneration":2});
    service
        .run(vec![row.clone()], |cx| {
            cx.observe_resident(&active, &b, true)?;
            assert_eq!(cx.state().liveness[cid]["state"], "connected");
            Ok(Value::Null)
        })
        .unwrap();
    launch_with(&service, &f["record"], &b, None).unwrap();
    service
        .run(vec![row], |cx| {
            clock.seconds.store(20, Ordering::Relaxed);
            cx.observe_resident(&active, &b, true)?;
            let mut stale = active.clone();
            stale["activeGeneration"] = 1.into();
            cx.observe_resident(&stale, &b, false)?;
            stale["activeGeneration"] = 2.into();
            stale["activeBinding"]["sessionId"] = "33333333-3333-4333-8333-333333333333".into();
            cx.observe_resident(&stale, &b, false)?;
            clock.seconds.store(38, Ordering::Relaxed);
            assert_eq!(cx.state().liveness[cid]["state"], "connected");
            let s = cx.subject(worker).unwrap();
            assert_eq!(s["lease"]["state"], "active");
            let t = cx.credential(cid, worker).unwrap();
            assert_eq!(
                cx.auth_code(&s, &c, &t.token, Some(t.version), &cx.now()),
                None
            );
            cx.observe_resident(&active, &b, false)?;
            clock.seconds.store(54, Ordering::Relaxed);
            assert_eq!(cx.subject(worker).unwrap()["lease"]["state"], "orphaned");
            cx.observe_resident(&active, &b, true)?;
            assert_eq!(cx.subject(worker).unwrap()["lease"]["state"], "orphaned");
            Ok(Value::Null)
        })
        .unwrap();
}

#[test]
fn successor_cannot_extend_grace_on_lost_tokens() {
    let root = tempfile::tempdir().unwrap();
    let clock = Arc::new(Clock::default());
    let mut service = Service::startup(root.path());
    service.hooks = Box::new(clock.clone());
    let f = jsjson::parse(FIXTURE).unwrap();
    let mut b = f["binding"].clone();
    b["kind"] = "resident".into();
    let c = controller(&b);
    let cid = text(&c["controllerId"]);
    launch_with(&service, &f["record"], &b, None).unwrap();
    let id = text(&f["record"]["id"]);
    let old = b["sessionId"].clone();
    service
        .run(vec![], |cx| {
            cx.observe_owner(&b, false)?;
            cx.local.credentials.clear();
            Ok(Value::Null)
        })
        .unwrap();
    b["sessionId"] = "33333333-3333-4333-8333-333333333333".into();
    let successor = Arc::new(json!({"id":b["sessionId"],"generation":2,"exitCode":null}));
    service
        .run(vec![successor], |cx| {
            clock.seconds.store(10, Ordering::Relaxed);
            cx.observe_owner(&b, true)?;
            assert_eq!(cx.state().liveness[cid]["session"]["sessionId"], old);
            assert_eq!(cx.subject(id).unwrap()["lease"]["state"], "active");
            clock.seconds.store(16, Ordering::Relaxed);
            cx.observe_owner(&b, true)?;
            assert_eq!(cx.state().liveness[cid]["state"], "connected");
            assert_eq!(cx.subject(id).unwrap()["lease"]["state"], "orphaned");
            Ok(Value::Null)
        })
        .unwrap();
}
