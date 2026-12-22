use super::*;
use crate::{
    methods::{agents, sessions},
    projection::sessions::Sessions,
    protocol::{ClientFrame, RequestFrame, ServerFrame},
    server::Connection,
    store::SessionStore,
};

const START: &str = "2026-12-15T00:00:00.123Z";
const END: &str = "2026-12-15T00:00:00.125Z";

fn activity(port: &Registry, kind: &str, time: &str) {
    port.row.lock().as_mut().unwrap()["fixtureActivity"] = json!({
        "kind":kind, "nativeSessionId":"bound", "providerTurnId":"interactive",
        "occurredAt":time, "latest":true
    });
}

fn acknowledge(service: &Arc<Control>, port: &Registry) -> Value {
    let mut state = service.read().unwrap();
    let t = &mut state["transition"];
    remove(t, "adoptionTurn");
    t["reason"] = "runtime-recovery".into();
    t["recovery"] = true.into();
    t["adoptionDeferred"] = true.into();
    state["activeBinding"]["grant"]["capabilities"] = json!([
        "thread.read",
        "thread.enqueue",
        "worker.start",
        "orchestrator.create"
    ]);
    let who = identity(&state);
    let receipt = json!({"actorSessionId":who["sessionId"],"mutationId":"reviewed",
        "packetHash":state["transition"]["packet"]["sha256"],
        "coverageId":state["transition"]["packet"]["coverageId"],
        "handledSourceIds":[],"account":"Reviewed in this conversation"});
    service.commit_phase(state, true).unwrap();
    activity(port, "task_started", START);
    service.start();
    service
        .execute("agent.strigoi.acknowledge", &receipt)
        .unwrap();
    service.wake();
    assert_eq!(service.inspect().unwrap()["readiness"], "held");
    who
}

#[test]
fn rejected_peer_and_four_workers_continue_once_after_native_completion() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, service, port, feed) = adoption_fixture_with_mode(&tmp, "manual-adoption");
    let who = acknowledge(&service, &port);
    let actor = &who["sessionId"];
    // Exercise the real preflight RPC paths, including concurrent batch dispatch.
    // The session core has no executor or running sessions.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut methods = MethodRegistry::broker(None, || 0);
    let ctx = service.shared.ctx.clone();
    let mut core = MethodRegistry::broker(None, || 0);
    {
        let _entered = rt.enter();
        sessions::core::register(
            &mut core,
            Arc::new(Sessions::from_retained(ctx.clone(), vec![]).unwrap()),
            SessionStore::new(tmp.path()),
            vec![],
            None,
            tmp.path().join("test.sock"),
        )
        .unwrap();
    }
    methods.session_core = core.sessions();
    methods.feed = Some(feed.clone());
    methods
        .reads(ctx.clone())
        .coordination
        .feed
        .set(Arc::downgrade(&feed))
        .unwrap();
    agents::live::register(&mut methods, ctx);
    let call = |method: &str, params: Value| {
        let request = ClientFrame::Request(RequestFrame {
            id: 1,
            method: method.into(),
            params: RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
        });
        match rt.block_on(methods.dispatch(&Connection::new().0, request)) {
            ServerFrame::Response { outcome, .. } => outcome,
            _ => panic!("missing RPC response"),
        }
    };
    let peer = json!({"actorSessionId":actor,"provider":"claude","cwd":"/work","reason":"review",
        "model":"opus","name":"peer","mutationId":"peer-1",
        "approval":{"kind":"per-create","quote":"private approval","channel":"terminal"}});
    assert_eq!(
        call("agent.orchestrator.create", peer).unwrap_err().code,
        "STRIGOI_FROZEN"
    );
    let workers: Vec<_> = (0..4)
        .map(|i| {
            json!({"cwd":"/work","provider":"claude","model":"sonnet",
        "prompt":format!("private brief {i}")})
        })
        .collect();
    let results = call(
        "agent.worker.startMany",
        json!({"actorSessionId":actor,"workers":workers}),
    )
    .unwrap();
    assert_eq!(array(&results).len(), 4);
    assert!(
        array(&results)
            .iter()
            .all(|r| r["ok"] == false && r["error"]["code"] == "STRIGOI_FROZEN"),
        "{results}"
    );
    service.wake();
    assert_eq!(port.checks.load(Ordering::Relaxed), 0);
    assert_eq!(port.recoveries.load(Ordering::Relaxed), 0);
    assert!(
        service
            .admission
            .acquire(&service.read().unwrap(), &who)
            .is_err()
    );
    activity(&port, "task_complete", END);
    service.wake();
    service.wake();
    let state = service.read().unwrap();
    assert_eq!(state["transition"]["phase"], "complete", "{state}");
    assert_eq!(port.recoveries.load(Ordering::Relaxed), 1);
    assert!(service.admission.acquire(&state, &who).is_ok());
    assert_eq!(
        port.checks.load(Ordering::Relaxed),
        1,
        "the original conversation needs exactly one follow-up"
    );
    assert_eq!(port.starts.load(Ordering::Relaxed), 0);
    let prompt = port.prompt.lock();
    assert!(prompt.contains("worker.start") && prompt.contains("orchestrator.create"));
    assert!(!prompt.contains("private"));
    assert!(!jsjson::stringify(&state).unwrap().contains("private"));
    let c = &state["transition"]["foregroundAdoption"]["continuation"];
    assert_eq!(c["status"], "rendered");
    assert_eq!(c["blocked"], "both");
    assert!(service.store.has_turn_intent(text(&c["id"]), &who).unwrap());
    service.dispose();
}

fn request(service: &Control, feed: &Feed, who: &Value) {
    let actor = text(&who["sessionId"]);
    for _ in 0..2 {
        assert_eq!(
            feed.dispatch_preflight(actor, "worker.start")
                .unwrap_err()
                .code,
            "STRIGOI_FROZEN"
        );
    }
    let state = service.read().unwrap();
    assert_eq!(
        state["transition"]["foregroundAdoption"]["continuation"]["status"],
        "pending"
    );
}

#[test]
fn foreground_continuation_never_uses_an_unrelated_receipt_or_turn() {
    for case in [
        "passive",
        "different",
        "cancelled",
        "newer",
        "revoked",
        "inbox",
        "suspended",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let (_, service, port, feed) = adoption_fixture_with_mode(&tmp, "manual-adoption");
        let who = acknowledge(&service, &port);
        if case == "different" {
            port.row.lock().as_mut().unwrap()["fixtureActivity"]["providerTurnId"] = "new".into();
            assert_eq!(
                feed.dispatch_preflight(text(&who["sessionId"]), "worker.start")
                    .unwrap_err()
                    .code,
                "STRIGOI_FROZEN"
            );
        } else if case != "passive" {
            request(&service, &feed, &who);
        }
        activity(&port, "task_complete", END);
        match case {
            "cancelled" => activity(&port, "turn_aborted", END),
            "newer" => {
                port.row.lock().as_mut().unwrap()["fixtureActivity"]["latest"] = false.into()
            }
            "revoked" => {
                let mut s = service.read().unwrap();
                s["activeBinding"]["grant"]["capabilities"] =
                    json!(["thread.read", "thread.enqueue"]);
                service.commit_phase(s, true).unwrap();
            }
            "inbox" => {
                let message = json!({"messageId":"10000000-0000-4000-8000-000000000650","message":"New operator brief"});
                service.execute("strigoi.submit", &message).unwrap();
            }
            "suspended" => {
                let row = port.row.lock().take();
                service
                    .execute("strigoi.suspend", &json!({"mutationId":"fixture-stop"}))
                    .unwrap();
                *port.row.lock() = row;
                service.wake();
                assert_eq!(port.recoveries.load(Ordering::Relaxed), 0);
                service
                    .execute("strigoi.resume", &json!({"mutationId":"fixture-resume"}))
                    .unwrap();
            }
            _ => {}
        }
        service.wake();
        service.wake();
        let state = service.read().unwrap();
        let c = &state["transition"]["foregroundAdoption"]["continuation"];
        assert_eq!(port.checks.load(Ordering::Relaxed), 0, "{case}: {c}");
        assert_eq!(port.starts.load(Ordering::Relaxed), 0, "{case}");
        if case == "cancelled" {
            assert!(service.admission.acquire(&state, &who).is_err());
        } else {
            assert_eq!(state["transition"]["phase"], "complete", "{case}: {state}");
            assert_eq!(port.recoveries.load(Ordering::Relaxed), 1, "{case}");
        }
        if matches!(case, "passive" | "different" | "cancelled") {
            assert!(c.is_null(), "{case}: {c}");
        } else {
            assert_eq!(c["status"], "cancelled", "{case}: {c}");
        }
        service.dispose();
    }
}

#[test]
fn foreground_continuation_waits_for_release_and_never_retypes_an_attempt() {
    for (flag, expected, writes) in [
        ("fixtureNormal", "rendered", 1),
        ("fixtureTakeControl", "unknown", 0),
        ("fixtureUncertain", "unknown", 1),
        ("fixtureRefused", "refused", 0),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let (_, service, port, feed) = adoption_fixture_with_mode(&tmp, "manual-adoption");
        let who = acknowledge(&service, &port);
        request(&service, &feed, &who);
        activity(&port, "task_complete", END);
        port.row.lock().as_mut().unwrap()["attachmentState"] = "controlled".into();
        service.wake();
        assert_eq!(port.recoveries.load(Ordering::Relaxed), 1);
        assert_eq!(port.checks.load(Ordering::Relaxed), 0);
        assert_eq!(service.inspect().unwrap()["readiness"], "ready");
        port.row.lock().as_mut().unwrap()["attachmentState"] = "detached".into();
        port.row.lock().as_mut().unwrap()[flag] = true.into();
        service.wake();
        port.row.lock().as_mut().unwrap()["attachmentState"] = "detached".into();
        port.row.lock().as_mut().unwrap()[flag] = false.into();
        service.wake();
        service.wake();
        let s = service.read().unwrap();
        let c = &s["transition"]["foregroundAdoption"]["continuation"];
        assert_eq!(c["status"], expected, "{flag}: {s}");
        assert_eq!(port.checks.load(Ordering::Relaxed), writes, "{flag}");
        assert!(service.store.has_turn_intent(text(&c["id"]), &who).unwrap());
        service.dispose();
        // A fresh controller can re-read the durable marker but cannot reclaim it.
        let restarted = Arc::new(Control::from_shared(
            service.shared.clone(),
            service.env.clone(),
            port.clone(),
            feed.admission.clone(),
        ));
        restarted.start();
        restarted.wake();
        assert_eq!(port.checks.load(Ordering::Relaxed), writes, "{flag}");
        assert_eq!(restarted.read().unwrap(), s);
        restarted.dispose();
    }
}
