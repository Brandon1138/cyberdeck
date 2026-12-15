use super::*;

const WORKER: &str = "11111111-1111-4111-8111-111111111111";
const NOW: &str = "2026-12-15T00:00:00.000Z";

struct Clock(&'static str);
impl Hooks for Clock {
    fn now(&self) -> String {
        self.0.to_owned()
    }
}

fn service(state: &Path) -> Service {
    let mut service = Service::startup(state);
    service.hooks = Box::new(Clock(NOW));
    service
}
fn worker() -> Arc<Value> {
    Arc::new(
        json!({"id":WORKER,"cwd":"/fixture/repo","createdAt":NOW,"attentionState":"needs-input"}),
    )
}
fn report(id: &str) -> Value {
    json!({"workerId":WORKER,"eventId":id,"kind":"PROGRESS","summary":"in progress"})
}
fn send(service: &Service, input: &Value) -> MethodResult {
    let request = Document(parse(input)?);
    service.run(vec![worker()], |cx| submit(cx, &request))
}

#[test]
fn request_orders_issues_strips_unknown_fields_and_preserves_surrogates() {
    let mut bad = report("   ");
    bad["structuredFacts"] = Value::Null;
    bad["evidenceRefs"] = json!(["ok", 4]);
    let failure = parse(&bad).unwrap_err();
    assert_eq!(failure.code, "INVALID_REQUEST");
    let expected = json!([
        {"origin":"string","code":"too_small","minimum":1,"inclusive":true,"path":["eventId"],
            "message":"Too small: expected string to have >=1 characters"},
        {"expected":"record","code":"invalid_type","path":["structuredFacts"],
            "message":"Invalid input: expected record, received null"},
        {"expected":"string","code":"invalid_type","path":["evidenceRefs",1],
            "message":"Invalid input: expected string, received number"}
    ]);
    assert_eq!(
        failure.message,
        jsjson::pretty(expected.as_array().unwrap()).unwrap()
    );
    let mut raw = report("  hello\u{feff}");
    raw["structuredFacts"] = jsjson::parse(r#"{"4":1e-7,"abc":"\ud800","__proto__":{}}"#).unwrap();
    raw["extra"] = true.into();
    let value = parse(&raw).unwrap();
    assert!(value.get("extra").is_none());
    assert_eq!(value["eventId"], "hello");
    assert_eq!(value["continuation"], "continuing");
    assert_eq!(value["interventionRequired"], false);
    assert_eq!(
        jsjson::stringify(&value["structuredFacts"]).unwrap(),
        r#"{"4":1e-7,"abc":"\ud800"}"#
    );
    let mut reordered = value.clone();
    reordered["structuredFacts"] = json!({"a":1,"b":2});
    let mut second = value;
    second["structuredFacts"] = json!({"b":2,"a":1});
    assert!(!same_input(&reordered, &second));
}

#[test]
fn role_and_semantic_checks_precede_registration_and_broker_restart_loses_custody() {
    let dir = tempfile::tempdir().unwrap();
    let mut model = service(dir.path());
    let mut invalid = report("first");
    invalid["kind"] = "DECISION_REQUEST".into();
    let request = parse(&invalid).unwrap();
    let orc = Arc::new(json!({"id":WORKER,"kind":"orchestrator"}));
    assert_eq!(
        model
            .run(vec![], |cx| submit(cx, &request))
            .unwrap_err()
            .code,
        "SESSION_NOT_FOUND"
    );
    assert_eq!(
        model
            .run(vec![orc], |cx| submit(cx, &request))
            .unwrap_err()
            .code,
        "WORKER_ROLE_REQUIRED"
    );
    assert_eq!(
        send(&model, &invalid).unwrap()["errorCode"],
        "INVALID_EVENT"
    );
    let path = dir
        .path()
        .join("orchestration/worker-coordination-v1.jsonl");
    assert!(!path.exists());
    let p = report("first");
    assert_eq!(send(&model, &p).unwrap()["code"], "accepted");
    let original = std::fs::read(&path).unwrap();
    assert_eq!(original.iter().filter(|&&b| b == b'\n').count(), 2);
    let restarted = service(dir.path());
    assert_eq!(send(&restarted, &p).unwrap_err().code, "OWNERSHIP_LOST");
    let mut changed = p.clone();
    changed["summary"] = "different".into();
    assert_eq!(
        send(&restarted, &changed).unwrap()["errorCode"],
        "EVENT_ID_COLLISION"
    );
    model.hooks = Box::new(Clock("2026-12-15T00:00:30.000Z"));
    assert_eq!(
        send(&model, &report("expired")).unwrap_err().code,
        "OWNERSHIP_LOST"
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn rejected_checkpoint_reserves_an_ordinal_and_only_matching_answer_clears_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let model = service(dir.path());
    let mut p = report("missing");
    p["kind"] = "CHECKPOINT".into();
    p["checkpointCorrelationId"] = "missing".into();
    let error = send(&model, &p).unwrap();
    assert_eq!(error["errorCode"], "CHECKPOINT_CORRELATION_INVALID");
    assert_eq!(send(&model, &p).unwrap(), error);
    model
        .run(vec![worker()], |cx| {
            let mut subject = cx.state().subjects[WORKER].clone();
            assert_eq!(subject["lifecycle"], "waiting");
            subject["decisionGate"] =
                json!({"state":"decision-gate","correlationId":"second","pausedAt":NOW});
            let checkpoints = ["first", "second"].map(|id| {
                json!({
                    "schemaVersion":1,"correlationId":id,"workerId":WORKER,
                    "controllerLeaseVersion":1,"requestedBy":subject["lease"]["controller"],
                    "mode":"decision-gate","state":"pending","requestedAt":NOW
                })
            });
            cx.commit(json!({"subjects":[subject],"checkpoints":checkpoints}))?;
            Ok(Value::Null)
        })
        .unwrap();
    for (n, id) in ["first", "second"].iter().enumerate() {
        p["eventId"] = json!(id);
        p["checkpointCorrelationId"] = json!(id);
        let ack = send(&model, &p).unwrap();
        assert_eq!(ack["sequence"], n + 1);
        model
            .run(vec![worker()], |cx| {
                assert_eq!(summary(cx.state(), WORKER), (n == 0, 0));
                let answered = &cx.state().checkpoints[&format!("{WORKER}\0{id}")];
                assert_eq!(answered["answeredByEventId"], *id);
                assert_eq!(answered["answeredAt"], NOW);
                assert_eq!(cx.state().events[*id]["ordinal"], n + 2);
                Ok(Value::Null)
            })
            .unwrap();
    }
}

#[test]
fn progress_merge_keeps_new_submission_hash_and_stable_unique_tail() {
    let dir = tempfile::tempdir().unwrap();
    let model = service(dir.path());
    let mut first = report("first");
    first["structuredFacts"] = json!({"n":1, "preserved":true});
    first["evidenceRefs"] = json!((0..16).map(|i| i.to_string()).collect::<Vec<_>>());
    assert_eq!(send(&model, &first).unwrap()["code"], "accepted");
    let mut next = report("second");
    next["structuredFacts"] = json!({"n":2});
    next["evidenceRefs"] = json!(["0", "16"]);
    let ack = send(&model, &next).unwrap();
    assert_eq!(
        ack,
        json!({"code":"accepted","eventId":"second","sequence":2,"supersededEventIds":["first"]})
    );
    model
        .run(vec![worker()], |cx| {
            let events = &cx.state().events;
            assert_eq!(events["first"]["state"], "superseded");
            assert_eq!(events["first"]["ordinal"], 2);
            let second = &events["second"];
            assert_eq!(second["structuredFacts"], json!({"n":2,"preserved":true}));
            assert_eq!(
                second["evidenceRefs"],
                json!((1..=16).map(|n| n.to_string()).collect::<Vec<_>>())
            );
            let original = enrich(
                &parse(&next)?,
                &json!({"taskId":WORKER}),
                "second",
                1,
                2,
                NOW.into(),
            );
            assert_eq!(
                second["submissionHash"],
                submission_hash(&jsjson::stringify(&original).unwrap())
            );
            Ok(Value::Null)
        })
        .unwrap();
    // TS compares a retry against the merged record before consulting receipts.
    assert_eq!(
        send(&model, &next).unwrap()["errorCode"],
        "EVENT_ID_COLLISION"
    );
    assert_eq!(send(&model, &first).unwrap()["code"], "duplicate");
}

#[test]
fn field_limits_use_code_points_payload_uses_utf8_and_bad_facts_do_not_recurse() {
    let mut p = report("limits");
    p["summary"] = "🚀".repeat(1024).into();
    assert!(validation::event(&p, 4096).is_none());
    p["summary"] = "🚀".repeat(1025).into();
    assert_eq!(
        validation::event(&p, 4096).unwrap().0,
        "FIELD_LIMIT_EXCEEDED"
    );
    assert_eq!(
        validation::event(&p, 16385).unwrap().0,
        "PAYLOAD_LIMIT_EXCEEDED"
    );
    p["summary"] = "ok".into();
    p["structuredFacts"] = json!({"field":["a".repeat(513)]});
    assert_eq!(
        validation::event(&p, 600).unwrap().1,
        "structuredFacts.field.0: Too big: expected string to have <=512 characters"
    );
    let deep = jsjson::document(&format!(
        "{{\"fact\":{}0{}}}",
        "[".repeat(4096),
        "]".repeat(4096)
    ))
    .unwrap();
    let mut request = Document(p);
    request["structuredFacts"] = deep.into_value();
    let parsed = Document(parse(&request.0).unwrap());
    let e = enrich(
        &parsed,
        &json!({"taskId":WORKER}),
        "limits",
        1,
        1,
        NOW.into(),
    );
    assert_eq!(
        validation::event(&e, jsjson::stringify(&e).unwrap().len())
            .unwrap()
            .1,
        "structuredFacts.fact: Invalid input"
    );
}

#[test]
fn rate_uses_inactive_timestamps_and_eviction_skips_pinned_and_other_workers() {
    let mut events = (0..256)
        .map(|n| {
            json!({"workerId":WORKER,"receivedAt":NOW,
        "ordinal":256-n,"sequence":n+1,"eventId":n.to_string(),"state":"active","kind":"EXCEPTION"})
        })
        .collect::<Vec<_>>();
    events[128]["state"] = "closed".into();
    let indexed = |events: &[Value]| {
        let mut state = State::default();
        apply_events(&mut state, events);
        state.history(WORKER)
    };
    let history = indexed(&events[109..129]);
    assert!(history.rate_limited("2026-12-15T00:00:59.999Z"));
    assert!(!history.rate_limited("2026-12-15T00:01:00.000Z"));
    events[128]["state"] = "active".into();
    let pinned = indexed(&events);
    assert!(
        pinned
            .enqueue(&report("full"), String::new(), NOW, || panic!("no ordinal"))
            .is_none()
    );
    events[100]["kind"] = "RISK".into();
    events[110]["kind"] = "RISK".into();
    events.push(
        json!({"workerId":"other","eventId":"other","ordinal":1,"sequence":500,"state":"active","kind":"RISK"}),
    );
    let history = indexed(&events);
    assert_eq!(history.max_sequence, 256);
    let mut ordinal = 256;
    let (changes, _) = history
        .enqueue(&report("evict"), String::new(), NOW, || {
            ordinal += 1;
            ordinal
        })
        .unwrap();
    assert_eq!(changes[0]["eventId"], "110");
    assert_eq!(changes[0]["state"], "closed");
    assert_eq!(changes[1]["ordinal"], 258);
}

fn apply_events(state: &mut State, events: &[Value]) {
    state
        .apply(
            json!({"subjects":[],"events":events,"checkpoints":[],"liveness":[],
        "handoffs":[], "receipts":[]}),
        )
        .unwrap();
}

#[test]
fn incremental_history_replaces_active_versions_and_recomputes_changed_submissions() {
    let mut state = State::default();
    let mut events = (0..20)
        .map(|i| {
            json!({"workerId":WORKER, "eventId":i.to_string(),
        "kind":"PROGRESS", "state":"active", "sequence":i+1, "ordinal":20-i, "receivedAt":NOW})
        })
        .collect::<Vec<_>>();
    apply_events(&mut state, &events);
    assert_eq!(state.history(WORKER).progress.unwrap()["eventId"], "19");
    events[19]["state"] = "superseded".into();
    events[18]["interventionRequired"] = true.into();
    apply_events(&mut state, &events[18..]);
    let history = state.history(WORKER);
    assert_eq!(history.max_sequence, 20);
    assert_eq!(history.active, 19);
    assert_eq!(state.unresolved(WORKER), 1);
    assert_eq!(history.progress.as_ref().unwrap()["eventId"], "18");
    assert_eq!(history.evictable.as_ref().unwrap()["eventId"], "17");
    assert!(history.rate_limited(NOW));
    events[19]["workerId"] = "other".into();
    events[18]["sequence"] = 18.into();
    apply_events(&mut state, &events[18..]);
    let changed = state.history(WORKER);
    assert_eq!(changed.max_sequence, 18);
    assert!(!changed.rate_limited(NOW));
    // First insertion wins a tied sequence even if its ordinal is later.
    assert_eq!(changed.progress.unwrap()["eventId"], "17");
    assert_eq!(state.history("other").max_sequence, 20);
    assert_eq!(state.history("other").active, 0);
}
