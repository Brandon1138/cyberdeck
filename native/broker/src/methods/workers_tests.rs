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
