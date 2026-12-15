//! WorkerEventChannel and the event-submit branch of WorkerCoordinationService.
//! The caller holds the coordination lock through registration, receipt lookup
//! and append. Enriched fields and the expected sequence come from one snapshot.
mod queue;
#[cfg(test)]
mod tests;
mod validation;

use super::*;
use queue::History;

const INPUT_FIELDS: &[&str] = &[
    "kind",
    "severity",
    "interventionRequired",
    "summary",
    "structuredFacts",
    "evidenceRefs",
    "changedAssumptions",
    "recommendedAction",
    "continuation",
    "checkpointCorrelationId",
];

pub(super) fn parse(raw: &(impl RequestParams + ?Sized)) -> MethodResult {
    validation::request(raw)
}

fn worker_events<'a>(state: &'a State, worker: &str) -> impl Iterator<Item = &'a Value> {
    state
        .event_ids
        .get(worker)
        .into_iter()
        .flatten()
        .filter_map(|id| state.events.get(id))
}

pub(super) fn summary(state: &State, worker_id: &str) -> (bool, usize) {
    let gate = state
        .subjects
        .get(worker_id)
        .is_some_and(|s| s["decisionGate"]["state"] == "decision-gate");
    let unresolved = worker_events(state, worker_id)
        .filter(|e| e["state"] == "active" && queue::pinned(e))
        .count();
    (gate, unresolved)
}

fn reject(event_id: &str, code: &str, message: impl Into<String>) -> Value {
    json!({"code":"rejected","eventId":event_id,"errorCode":code,"message":message.into()})
}

fn collision(previous: &Value) -> Value {
    json!({"code":"rejected","eventId":previous["eventId"],"sequence":previous["sequence"],
        "errorCode":"EVENT_ID_COLLISION","message":"eventId already names different payload"})
}

fn same_input(previous: &Value, request: &Value) -> bool {
    INPUT_FIELDS
        .iter()
        .all(|&key| match (previous.get(key), request.get(key)) {
            // Equality of JS objects here includes the order of structured facts.
            (Some(a), Some(b)) => jsjson::stringify(a).ok() == jsjson::stringify(b).ok(),
            (None, None) => true,
            _ => false,
        })
}

fn registration(cx: &Context<'_>, session: &Value, worker: &str) -> MethodResult {
    let actor = cx.parent_controller(session)?.unwrap_or_else(|| {
        let id = format!("worker-reporting:{worker}");
        json!({"controllerId":id,"familyId":id,
                "scope":{"kind":"session-family","scopeId":format!("worker:{worker}")}})
    });
    let mut input = super::registration::input_for(session, Some(&actor));
    input["mutationId"] = format!("worker-reporting:register:{worker}").into();
    input["actor"] = actor.clone();
    input["controller"] = actor;
    // The reporting facade observes attention, independent of execution state.
    input["lifecycle"] = if session["attentionState"] == "needs-input" {
        "waiting"
    } else {
        "working"
    }
    .into();
    input["reason"] = "register worker reporting channel".into();
    Ok(input)
}

fn credential(cx: &mut Context<'_>, worker: &str) -> Result<(Value, String, u64), RpcError> {
    if !cx.state().subjects.contains_key(worker) {
        let session = cx.session(worker).expect("worker checked at channel entry");
        let input = registration(cx, session, worker)?;
        let result = cx.register(&input)?;
        // P2-MERGE(p2-orch): after registration fsync and before event auth, share
        // this process-local (controllerId,workerId)->(leaseToken,leaseVersion)
        // entry with control and instruction authority. Never restore on restart.
        cx.cache(
            text(&input["controller"]["controllerId"]),
            worker,
            &result["outcomes"][0],
        );
    }
    let missing = || {
        RpcError::new(
            "OWNERSHIP_LOST",
            format!(
                "Worker {worker} has no current controller; acquire or adopt control explicitly"
            ),
        )
    };
    let subject = cx.state().subjects.get(worker).ok_or_else(missing)?;
    let observed = cx.expired_copy(subject, &cx.now());
    let lease = &observed["lease"];
    let owner = lease.get("controller").ok_or_else(missing)?;
    let expiry = millis(text(&lease["expiresAt"]));
    let now = millis(&cx.now());
    if let Some(cached) = cx.credential(text(&owner["controllerId"]), worker)
        && cached.version == num(&lease["version"])
        && lease["state"] == "active"
        && expiry > now
    {
        return Ok((owner.clone(), cached.token.clone(), cached.version));
    }
    Err(RpcError::new(
        "OWNERSHIP_LOST",
        format!(
            "Broker holds no current reporting credential for worker {worker}; acquire or adopt control explicitly"
        ),
    ))
}

fn enrich(
    p: &Value,
    origin: &Value,
    id: &str,
    version: u64,
    sequence: u64,
    now: String,
) -> jsjson::Document {
    let mut event = jsjson::Document(json!({
        "schemaVersion":1,"eventId":id,"sequence":sequence,"workerId":p["workerId"],"taskId":origin["taskId"]
    }));
    if let Some(wave) = origin.get("waveId") {
        event["waveId"] = wave.clone();
    }
    event["controllerLeaseVersion"] = version.into();
    extend(&mut event, p, INPUT_FIELDS);
    event["timestamp"] = now.into();
    event
}

pub(super) fn submit(cx: &mut Context<'_>, p: &Value) -> MethodResult {
    let worker = text(&p["workerId"]);
    let session = cx.session(worker).ok_or_else(|| {
        RpcError::new(
            "SESSION_NOT_FOUND",
            format!("Session {worker} was not found"),
        )
    })?;
    if session["kind"]
        .as_str()
        .is_some_and(|kind| kind != "worker")
    {
        return Err(RpcError::new(
            "WORKER_ROLE_REQUIRED",
            format!("Session {worker} is not a worker"),
        ));
    }
    let id = p["eventId"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| cx.id());
    if let Some(message) = validation::semantics(p) {
        return Ok(reject(&id, "INVALID_EVENT", message));
    }
    let previous = cx.state().events.get(&id).cloned();
    if let Some(prior) = &previous
        && !same_input(prior, p)
    {
        return Ok(collision(prior));
    }
    let (owner, token, version) = credential(cx, worker)?;
    let suffix = if previous.is_some() {
        "retry".into()
    } else {
        format!("lease:{version}")
    };
    let mutation = format!("worker-event:{worker}:{id}:{suffix}");
    if let Some(receipt) = cx.receipt(&mutation, "event-submit")? {
        return validation::ack(&receipt["result"]);
    }
    let (ack, changes) = if let Some(prior) = previous {
        (retry(prior), json!({}))
    } else {
        let history = History::scan(worker_events(cx.state(), worker), worker);
        let subject = &cx.state().subjects[worker];
        let event = enrich(
            p,
            &subject["origin"],
            &id,
            version,
            history.max_sequence + 1,
            cx.now(),
        );
        evaluate(cx, &event, history, &owner, &token)
    };
    cx.persist(&mutation, "event-submit", &ack, changes, None)?;
    // P2-MERGE(p2-startup): after coordination fsync, project the committed
    // transaction's events in order with the updated subjects (worker.report
    // received keyed by workerId and SHA-256(eventId), then resolution if any).
    // P2-MERGE(p2-notify): after activity, publish original unmerged WorkerEvent
    // and accepted/superseded ack once per eventId (4096-ID FIFO), mark workerId
    // changed for attention, and queue producer.event for inbox and notices.
    // Observer failures cannot change the committed acknowledgement.
    validation::ack(&ack)
}

// JSON.stringify has already decoded our UTF-16 sentinel representation.
// Hash its actual UTF-8 bytes, including any literal U+FDD0 strings.
fn submission_hash(body: &str) -> String {
    hex::encode(Sha256::digest(body.as_bytes()))
}

fn retry(mut prior: Value) -> Value {
    // The channel resubmits the entire StoredWorkerEvent. Check the payload
    // size before WorkerEventSchema strips storage-only fields for hashing.
    let bytes = jsjson::stringify(&prior).expect("stored JSON event").len();
    if let Some((code, message)) = validation::event(&prior, bytes) {
        return reject(
            &jsjson::utf16_slice(text(&prior["eventId"]), 0, Some(256)),
            code,
            message,
        );
    }
    let hash = prior["submissionHash"].take();
    let fields = prior.as_object_mut().expect("stored event");
    for key in [
        "ordinal",
        "receivedAt",
        "submissionHash",
        "state",
        "supersededBy",
        "resolvedAt",
        "resolvedBy",
    ] {
        fields.shift_remove(key);
    }
    if hash != submission_hash(&jsjson::stringify(&prior).expect("validated event")) {
        return collision(&prior);
    }
    json!({"code":"duplicate","eventId":prior["eventId"],"sequence":prior["sequence"]})
}

fn evaluate(
    cx: &mut Context<'_>,
    event: &Value,
    history: History,
    owner: &Value,
    token: &str,
) -> (Value, Value) {
    let worker = text(&event["workerId"]);
    let id = text(&event["eventId"]);
    let body = jsjson::stringify(event).expect("enriched JSON event");
    if let Some((code, message)) = validation::event(event, body.len()) {
        return (
            reject(&jsjson::utf16_slice(id, 0, Some(256)), code, message),
            json!({}),
        );
    }
    let now = cx.now();
    let subject = &cx.state().subjects[worker];
    let current = cx.expired_copy(subject, &now);
    if let Some(code) = cx.auth_code(
        &current,
        owner,
        token,
        Some(num(&event["controllerLeaseVersion"])),
        &now,
    ) {
        let ack = reject(id, code, auth_message(code, &current));
        let changes = if current == *subject {
            json!({})
        } else {
            json!({"subjects":[current]})
        };
        return (ack, changes);
    }
    if history.rate_limited(&now) {
        return (
            reject(
                id,
                "RATE_LIMITED",
                "worker event rate exceeds 20 per 60000ms",
            ),
            json!({}),
        );
    }
    let Some((events, ack)) = history.enqueue(event, submission_hash(&body), &now, || cx.ordinal())
    else {
        return (
            reject(
                id,
                "QUEUE_LIMIT_EXCEEDED",
                "worker queue limit 256 reached by pinned events",
            ),
            json!({}),
        );
    };
    let mut updated = renewed(&current, &now);
    let mut checkpoints = Vec::new();
    if let Some(correlation) = event["checkpointCorrelationId"].as_str() {
        let checkpoint = cx
            .state()
            .checkpoints
            .get(&format!("{worker}\0{correlation}"));
        let Some(answered) = answer(checkpoint, &mut updated, event, &now) else {
            return (
                reject(
                    id,
                    "CHECKPOINT_CORRELATION_INVALID",
                    format!("no pending checkpoint {correlation} for worker"),
                ),
                json!({}),
            );
        };
        checkpoints.push(answered);
    }
    let heartbeat = cx.connected(owner, &now, "authenticated event submission");
    (
        ack,
        json!({"subjects":[updated],"events":events,"checkpoints":checkpoints,"liveness":[heartbeat]}),
    )
}

fn answer(
    checkpoint: Option<&Value>,
    subject: &mut Value,
    event: &Value,
    now: &str,
) -> Option<Value> {
    let mut record = checkpoint?.clone();
    if event["kind"] != "CHECKPOINT"
        || record["state"] != "pending"
        || record["workerId"] != event["workerId"]
    {
        return None;
    }
    record["state"] = "answered".into();
    record["answeredByEventId"] = event["eventId"].clone();
    record["answeredAt"] = now.into();
    let gate = &subject["decisionGate"];
    if record["mode"] == "decision-gate"
        && gate["state"] == "decision-gate"
        && gate["correlationId"] == record["correlationId"]
    {
        subject["decisionGate"] = json!({"state":"none"});
    }
    Some(record)
}
