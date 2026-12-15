use super::*;

struct ExitBeforeCommit {
    sessions: Vec<Arc<Value>>,
    reads: AtomicU64,
}

impl Hooks for ExitBeforeCommit {
    fn records(&self, _: &Agents) -> Result<Vec<Arc<Value>>, RpcError> {
        let mut snapshot = self.sessions.clone();
        if self.reads.fetch_add(1, Ordering::Relaxed) > 0 {
            let r = snapshot.iter_mut().find(|r| r["id"] == WORKER).unwrap();
            Arc::make_mut(r)["exitCode"] = json!(0);
        }
        Ok(snapshot)
    }
}

#[test]
fn exit_after_preflight_persists_only_the_abort_receipt() {
    let (dir, mut service, f) = setup();
    service.hooks = Box::new(ExitBeforeCommit {
        sessions: f.sessions.lock().clone(),
        reads: AtomicU64::default(),
    });
    let response = call(&service, HANDOFF, &first_handoff()).unwrap();
    assert_eq!(response["committed"], false);
    assert_eq!(response["blocked"][0]["code"], "WORKER_TERMINAL");
    assert_eq!(response["blocked"][1]["code"], "NOT_ELIGIBLE");
    assert_eq!(response["delivery"], "not-attempted");
    let state = store::WorkerCoordinationStore::new(dir.path())
        .replay_copy()
        .unwrap();
    assert!(state.subjects.is_empty() && state.handoffs.is_empty() && state.audits.is_empty());
    assert_eq!(state.receipts.len(), 1);
    assert_eq!(state.receipts[0]["result"]["committed"], false);
    assert!(service.local.lock().credentials.is_empty());
}

#[test]
fn binding_and_scope_failures_never_write_a_partial_batch() {
    let (dir, service, _) = setup();
    let mut request = first_handoff();
    request["recipientSessionId"] = MANUAL.into();
    assert_eq!(
        call(&service, HANDOFF, &request).unwrap_err().code,
        "RECIPIENT_UNBOUND"
    );
    request["recipientSessionId"] = PEER.into();
    request["workerIds"] = json!([WORKER, PEER]);
    assert_eq!(
        call(&service, HANDOFF, &request).unwrap_err().code,
        "RECIPIENT_IS_TARGET"
    );
    let mut bindings = String::new();
    for line in std::str::from_utf8(BINDINGS).unwrap().lines() {
        let mut row = jsjson::parse(line).unwrap();
        if row["sessionId"] == PEER {
            row["grant"]["scope"] = json!({"kind":"workspace","cwd":"/different"});
        }
        bindings.push_str(&jsjson::stringify(&row).unwrap());
        bindings.push('\n');
    }
    fs::write(dir.path().join("orchestration/bindings.jsonl"), bindings).unwrap();
    let err = call(&service, HANDOFF, &first_handoff()).unwrap_err();
    assert_eq!(err.code, "RECIPIENT_SCOPE_VIOLATION");
    assert_eq!(
        err.message,
        format!(
            "Workers {WORKER}, {MANUAL} are outside recipient grant scope workspace:/different"
        )
    );
    assert!(!dir.path().join(LOG).exists());
}

#[test]
fn matching_retry_does_not_forward_unknown_fields_or_invalid_credential_data() {
    let row = jsjson::document(std::str::from_utf8(prefix(1)).unwrap()).unwrap();
    let mut receipt = row["receipts"][0].clone();
    receipt["result"]["outcomes"][0]["extra"] = json!({"untrusted":"data"});
    assert!(
        replay(&receipt).unwrap()["outcomes"][0]
            .get("extra")
            .is_none()
    );
    receipt["result"]["outcomes"][0]["leaseToken"] = "short".into();
    let err = replay(&receipt).unwrap_err();
    assert_eq!(err.code, "INVALID_REQUEST");
    assert!(err.message.contains("leaseToken"));
}

#[test]
fn same_controller_handoff_uses_a_new_fence_and_heartbeat_cannot_be_forged() {
    let (_dir, service, _) = setup();
    call(&service, HANDOFF, &first_handoff()).unwrap();
    let cid = format!("orchestrator:fleet:peer:{PEER}");
    let token = service.local.lock().credentials[&(cid.clone(), WORKER.into())]
        .token
        .clone();
    let mut request = first_handoff();
    request["mutationId"] = "again".into();
    let result = call(&service, HANDOFF, &request).unwrap();
    assert_eq!(result["transferred"][0]["code"], "ALREADY_CONTROLLED");
    service
        .run(vec![], |cx| {
            let s = &cx.state().subjects[WORKER];
            let c = &s["lease"]["controller"];
            assert_eq!(
                cx.auth_code(s, c, &token, Some(2), &cx.now()),
                Some("OWNERSHIP_LOST")
            );
            assert_eq!(
                cx.auth_code(s, c, &token, Some(3), &cx.now()),
                Some("LEASE_TOKEN_INVALID")
            );
            let new = cx.credential(&cid, WORKER).unwrap();
            assert_ne!(token, new.token);
            assert_eq!(
                cx.auth_code(s, c, &new.token, Some(new.version), &cx.now()),
                None
            );
            Ok(Value::Null)
        })
        .unwrap();
}

#[test]
fn legacy_named_member_request_hash_replays_only_the_matching_directive() {
    // SHA-256 from the TS legacyHashHandoffRequest derivation with the first
    // oracle manifest's [{subjectId,name}] sorted by key, in member order.
    let old = "c484ec68f8cefc31b8be8ce8a184e4baa9437a6f536fe3d1ba38534ca1620a59";
    let (dir, service, _) = setup();
    let mut request = first_handoff();
    let response = call(&service, HANDOFF, &request).unwrap();
    let path = dir.path().join(LOG);
    let mut row = jsjson::parse_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        row["receipts"][0]["requestHash"],
        "2663a1bb39088b1194c85606672f850378b914478a104d0ef6012f5cb9f2fef1"
    );
    row["receipts"][0]["requestHash"] = old.into();
    let bytes = jsjson::stringify(&row).unwrap() + "\n";
    fs::write(&path, &bytes).unwrap();
    assert_eq!(call(&service, HANDOFF, &request).unwrap(), response);
    request["workerIds"] = json!([MANUAL, WORKER]);
    assert_eq!(
        call(&service, HANDOFF, &request).unwrap_err().code,
        "MUTATION_ID_COLLISION"
    );
    assert_eq!(fs::read_to_string(path).unwrap(), bytes);
}

#[test]
fn unsafe_lease_version_is_rejected_before_publication() {
    let (dir, service, _) = setup();
    let path = dir.path().join(LOG);
    let mut first = jsjson::parse_slice(prefix(1)).unwrap();
    first["subjects"][0]["lease"]["version"] = jsjson::MAX_SAFE_INTEGER.into();
    let before = jsjson::stringify(&first).unwrap() + "\n";
    fs::write(&path, &before).unwrap();
    let request = json!({"actorSessionId":ACTOR,"workerId":WORKER,"scope":"worker","action":"adopt","reason":"recover"});
    let err = call(&service, LEASE, &request).unwrap_err();
    assert_eq!(err.code, "INVALID_REQUEST");
    let issues = jsjson::parse(&err.message).unwrap();
    assert_eq!(issues[0]["path"], json!(["outcomes", 0, "leaseVersion"]));
    assert_eq!(fs::read_to_string(path).unwrap(), before);
    assert_eq!(service.shared.generation(Cache::Replay), 0);
    assert!(service.local.lock().credentials.is_empty());
}

#[test]
fn event_submission_and_actor_pages_share_recovered_catalog_and_replay_generation() {
    let (dir, _, _) = setup();
    let data = cases();
    let record = array(&data["sessions"])
        .iter()
        .find(|r| r["id"] == WORKER)
        .unwrap();
    let snapshot = json!({"eventId":WORKER,"recordType":"session.snapshot",
        "record":record,"persistedAt":data["now"]});
    fs::create_dir(dir.path().join("sessions")).unwrap();
    fs::write(
        dir.path().join("sessions/catalog.jsonl"),
        jsjson::stringify(&snapshot).unwrap() + "\n",
    )
    .unwrap();
    let service = Service::startup(dir.path());
    let query = json!({"actorSessionId":ACTOR,"workerId":WORKER});
    assert_eq!(call(&service, EVENTS, &query).unwrap()["returned"], 0);
    let report = json!({"workerId":WORKER,"kind":"PROGRESS","eventId":"first","summary":"ready"});
    assert_eq!(call(&service, SUBMIT, &report).unwrap()["code"], "accepted");
    let page = call(&service, EVENTS, &query).unwrap();
    assert_eq!(page["returned"], 1);
    assert_eq!(page["events"][0]["eventId"], "first");
    assert_eq!(service.shared.generation(Cache::Replay), 2);
    assert_eq!(
        call(&service, SUBMIT, &report).unwrap()["code"],
        "duplicate"
    );
    assert_eq!(service.shared.generation(Cache::Replay), 3);
    assert_eq!(call(&service, EVENTS, &query).unwrap()["returned"], 1);
}

#[test]
fn reset_disconnects_once_and_never_disconnects_a_successor() {
    let (dir, service, _) = setup();
    let data = cases();
    let prior = &data["bindings"][0];
    let path = dir.path().join("orchestration/bindings.jsonl");
    let reset = json!({"recordType":"reset","key":"fleet","resetAt":data["now"]});
    let mut bindings = std::str::from_utf8(BINDINGS).unwrap().to_owned();
    bindings += &(jsjson::stringify(&reset).unwrap() + "\n");
    fs::write(&path, &bindings).unwrap();
    let removed = || lifecycle::binding_removed(service.shared.clone(), prior).unwrap();
    removed();
    let log = dir.path().join(LOG);
    let bytes = fs::read(&log).unwrap();
    let row = jsjson::parse_slice(&bytes).unwrap();
    assert_eq!(row["liveness"][0]["session"]["sessionId"], ACTOR);
    assert_eq!(
        row["liveness"][0]["reason"],
        "broker confirmed orchestrator binding removal"
    );
    removed();
    assert_eq!(fs::read(&log).unwrap(), bytes);
    assert_eq!(service.shared.generation(Cache::Replay), 1);
    let mut next = prior.clone();
    next["sessionId"] = MANUAL.into();
    next["grant"]["subjectSessionId"] = MANUAL.into();
    bindings += &(jsjson::stringify(&next).unwrap() + "\n");
    fs::write(&path, &bindings).unwrap();
    run_startup_liveness(dir.path(), array(&data["sessions"])).unwrap();
    let before = fs::read(&log).unwrap();
    removed();
    assert_eq!(fs::read(&log).unwrap(), before);
    let state = store::WorkerCoordinationStore::new(dir.path())
        .replay_copy()
        .unwrap();
    let current = state
        .liveness
        .iter()
        .find(|l| l["controller"]["controllerId"] == "orchestrator:fleet")
        .unwrap();
    assert_eq!(current["state"], "connected");
    assert_eq!(current["session"]["sessionId"], MANUAL);
}
