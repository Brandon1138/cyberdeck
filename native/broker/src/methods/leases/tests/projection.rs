use super::*;

pub(super) fn pending(service: &Service, worker: &str) {
    service
        .run(vec![], |cx| {
            let lease = &cx.state().subjects[worker]["lease"];
            let pending = json!({
                "schemaVersion":1,"correlationId":"hold","workerId":worker,
                "controllerLeaseVersion":lease["version"],"requestedBy":lease["controller"],
                "mode":"decision-gate","state":"pending","requestedAt":cx.now()
            });
            cx.commit(json!({"checkpoints":[pending]}))?;
            Ok(Value::Null)
        })
        .unwrap();
}

#[test]
fn connected_observation_survives_refresh_on_first_page_and_ack_after_stored_expiry() {
    let (_dir, service, f) = setup();
    service
        .run(f.sessions.lock().clone(), |cx| {
            let c = controller(&cx.require_binding(PEER)?);
            cx.observe_session(&c, PEER, false, false)?;
            Ok(Value::Null)
        })
        .unwrap();
    let transfer = call(&service, HANDOFF, &first_handoff()).unwrap();
    *f.now.lock() = "2026-12-15T00:01:00.000Z".into();
    let mut query = json!({"actorSessionId": PEER, "workerId": MANUAL});
    let first = call(&service, EVENTS, &query).unwrap();
    assert_eq!(first["state"][0]["leaseState"], "active");
    assert_eq!(
        first["state"][0]["leaseExpiresAt"],
        "2026-12-15T00:01:30.000Z"
    );
    query["acknowledgeHandoffIds"] = json!([transfer["handoffId"]]);
    let ack = call(&service, EVENTS, &query).unwrap();
    assert_eq!(ack["state"], first["state"]);
    assert_eq!(
        ack["acknowledgedHandoffIds"],
        query["acknowledgeHandoffIds"]
    );
}

#[test]
fn pending_checkpoints_survive_peek_and_poll_in_either_order_after_invalidation() {
    for peek_first in [true, false] {
        let (_dir, service, _) = setup();
        call(&service, HANDOFF, &first_handoff()).unwrap();
        pending(&service, WORKER);
        // Notification settlement and the writable poll have distinct views
        // over one replay. Neither consumer owns the pending table.
        let inbox = Agents::new(service.shared.clone());
        let params = json!({"actorSessionId": PEER, "workerId": WORKER});
        let peek = || inbox.peek(&params).unwrap();
        let count =
            || call(&service, EVENTS, &params).unwrap()["state"][0]["pendingCheckpoints"].clone();
        for first in [peek_first, !peek_first] {
            if first {
                peek();
            }
            assert_eq!(count(), 1);
            peek();
            assert_eq!(count(), 1);
            service
                .run(vec![], |cx| {
                    cx.commit(json!({}))?;
                    Ok(Value::Null)
                })
                .unwrap();
        }
        let answer = json!({"workerId": WORKER, "kind":"CHECKPOINT", "eventId":"answer",
            "summary":"done", "checkpointCorrelationId":"hold"});
        assert_eq!(call(&service, SUBMIT, &answer).unwrap()["code"], "accepted");
        peek();
        assert_eq!(count(), 0);
    }
}

#[test]
fn reports_use_retained_catalog_including_protections_and_evidence_hold() {
    let (dir, _, _) = setup();
    let data = cases();
    let mut record = array(&data["sessions"])
        .iter()
        .find(|r| r["id"] == WORKER)
        .unwrap()
        .clone();
    for field in ["createdAt", "updatedAt"] {
        record[field] = "2020-01-01T00:00:00.000Z".into();
    }
    record["exitCode"] = 0.into();
    record["executionState"] = "exited".into();
    record["attentionState"] = "done".into();
    store::SessionStore::new(dir.path()).put(&record).unwrap();
    let service = Service::startup(dir.path());
    let report = |event: &str| {
        call(
            &service,
            SUBMIT,
            &json!({
                "workerId":WORKER,"kind":"PROGRESS","eventId":event,"summary":"ready"
            }),
        )
    };
    assert!(service.pages.retained_sessions().unwrap().is_empty());
    let err = report("retired").unwrap_err();
    assert_eq!(err.code, "SESSION_NOT_FOUND");
    assert_eq!(err.message, format!("Session {WORKER} was not found"));
    assert!(!dir.path().join(LOG).exists());
    assert_eq!(service.shared.generation(Cache::Replay), 0);
    assert!(service.local.lock().credentials.is_empty());

    let evidence = dir.path().join("orchestration/strigoi");
    fs::create_dir_all(&evidence).unwrap();
    let state = json!({"schemaVersion":1, "retainedSessionIds":[WORKER], "deletions":[]});
    let body = json!({"state":state, "sha256":hash_json(&state).unwrap()});
    let safety = evidence.join("evidence-safety.json");
    fs::write(&safety, jsjson::stringify(&body).unwrap()).unwrap();
    service.shared.invalidate(Cache::Catalog);
    assert_eq!(report("protected").unwrap()["code"], "accepted");

    // Corrupt evidence must skip destructive retention, just as on startup.
    fs::write(&safety, "{}").unwrap();
    service.shared.invalidate(Cache::Catalog);
    assert_eq!(report("held").unwrap()["code"], "accepted");
    let bytes = fs::read(dir.path().join(LOG)).unwrap();
    fs::remove_file(safety).unwrap();
    service.shared.invalidate(Cache::Catalog);
    assert_eq!(report("again").unwrap_err().code, "SESSION_NOT_FOUND");
    assert_eq!(fs::read(dir.path().join(LOG)).unwrap(), bytes);
}

#[test]
fn durable_unicode_round_trips_at_schema_bounds_and_diagnostics_count_lone_units() {
    let (dir, service, _) = setup();
    let path = dir.path().join(LOG);
    let mut handoff = first_handoff();
    let directive = jsjson::parse(&format!(r#""{}\ud800""#, "🙂".repeat(2047))).unwrap();
    handoff["directive"] = directive.clone();
    call(&service, HANDOFF, &handoff).unwrap();
    let report =
        json!({"workerId":WORKER,"kind":"RISK","eventId":"long","summary":"🙂".repeat(1024)});
    assert_eq!(call(&service, SUBMIT, &report).unwrap()["code"], "accepted");
    let replayed = store::WorkerCoordinationStore::new(dir.path())
        .replay_copy()
        .unwrap();
    assert_eq!(replayed.handoffs[0]["directive"], directive);
    assert_eq!(replayed.events[0]["summary"], report["summary"]);
    let bytes = fs::read(&path).unwrap();
    let mut row = jsjson::parse_slice(bytes.split(|&b| b == b'\n').next().unwrap()).unwrap();
    row["transactionId"] = Uuid::new_v4().to_string().into();
    row["handoffs"][0]["directive"] = format!("{}x", text(&directive)).into();
    let err = service
        .run(vec![], |cx| {
            cx.commit(row)?;
            Ok(Value::Null)
        })
        .unwrap_err();
    assert_eq!(err.code, "INVALID_REQUEST");
    let issues = jsjson::parse(&err.message).unwrap();
    assert_eq!(array(&issues).len(), 1);
    assert_eq!(issues[0]["path"], json!(["handoffs", 0, "directive"]));
    assert_eq!(issues[0]["maximum"], 2048);
    assert_eq!(fs::read(&path).unwrap(), bytes);

    // Independent TS-written journal, including lone units, bypasses the writer.
    fs::write(&path, EXPECTED).unwrap();
    let from_ts = store::WorkerCoordinationStore::new(dir.path())
        .replay_copy()
        .unwrap();
    assert!(
        from_ts
            .handoffs
            .iter()
            .any(|h| zod_len(text(&h["directive"])) == 1026)
    );
    assert!(
        from_ts
            .events
            .iter()
            .any(|e| e["summary"] == "🙂".repeat(513))
    );
}
