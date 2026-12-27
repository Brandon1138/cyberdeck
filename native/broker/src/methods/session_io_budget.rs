//! WorkerCoordinationService.adjustBudget. The shared writer performs
//! schema ordering, exclusive journal selection, sync and replay invalidation.
use super::*;
use crate::{
    runtime::timestamp,
    store::{
        attention,
        coordination_write::{Error, Journal},
    },
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const OP: &str = "budget-adjust";
fn journal_error(e: Error) -> RpcError {
    match e {
        Error::Store(e) => store_error(e),
        Error::Refused(message) => RpcError::new("INVALID_REQUEST", message),
    }
}
pub(super) fn adjust(io: &SessionIo, cmd: &Value) -> MethodResult {
    let shared = &io.local.sessions.shared;
    let root = &shared.ctx.state_dir;
    let gate = attention::authority(root).map_err(store_error)?;
    let _ownership = gate.lock();
    let result = shared
        .coordination
        .locked(root, shared, |journal| Ok(adjust_locked(journal, cmd)))
        .map_err(journal_error)??;
    // The writer's SQLite transaction has closed. A replay has no budget
    // observer side effects, but the command itself still publishes once.
    if result["idempotentReplay"] == false {
        io.budget_updated();
        if let Some(notify) = io.adjusted.get() {
            notify(text(&cmd["workerId"]), &result["budget"]);
        }
        if let Some(feed) = shared.coordination.feed.get().and_then(|f| f.upgrade())
            && let Err(e) =
                feed.append_budget_notification(text(&cmd["workerId"]), &result["budget"])
        {
            tracing::warn!(code=%e.code,"Committed budget observation failed");
        }
    }
    Ok(result)
}

fn adjust_locked(journal: &mut Journal<'_>, cmd: &Value) -> MethodResult {
    let id = text(&cmd["workerId"]);
    let mutation = text(&cmd["mutationId"]);
    let state = journal.state();
    let Some(subject) = state.subjects.get(id).filter(|s| s["budget"].is_object()) else {
        return Err(RpcError::new(
            "WORKER_NOT_BUDGETED",
            format!("Worker {id} has no scoped budget"),
        ));
    };
    let direction = if cmd["action"] == "extend-budget" {
        "extend"
    } else {
        "reduce"
    };
    // canonicalJson sorts this flat request by UTF-16 key.
    let request = json!({"amount":cmd["amount"],"direction":direction,"expectedRevision":cmd["expectedRevision"],
        "reason":cmd["reason"],"subjectId":id});
    let hash = hex::encode(Sha256::digest(jsjson::to_vec(&request).map_err(internal)?));
    if let Some(raw) = journal.receipt_bytes(mutation).map_err(store_error)? {
        let receipt = jsjson::document(&raw).map_err(internal)?;
        let collision = |prior: &str| {
            RpcError::new(
                "MUTATION_ID_COLLISION",
                format!("mutation {mutation} already used for {prior}"),
            )
        };
        if receipt["operation"] != OP {
            return Err(collision(text(&receipt["operation"])));
        }
        if receipt["requestHash"] != hash {
            return Err(collision("a different budget-adjust request"));
        }
        let result = &receipt["result"];
        if result["operation"] != OP
            || !result["budget"].is_object()
            || result["revision"].as_u64().is_none()
        {
            return Err(RpcError::new(
                "INVALID_REQUEST",
                "Invalid budget mutation receipt",
            ));
        }
        return Ok(
            json!({"subjectId":result["subjectId"],"mutationId":result["mutationId"],
            "revision":result["revision"],"idempotentReplay":true}),
        );
    }
    if subject["subjectKind"] != "worker" {
        return Err(RpcError::new(
            "BUDGET_UNSUPPORTED_SUBJECT",
            format!("Subject {id} is not a worker"),
        ));
    }
    let current = &subject["budget"];
    let revision = jsjson::js_number_to_index(&current["revision"])
        .ok_or_else(|| internal("Invalid budget revision"))?;
    let expected = jsjson::js_number_to_index(&cmd["expectedRevision"]).expect("checked revision");
    if revision != expected {
        return Err(RpcError::new(
            "BUDGET_REVISION_CONFLICT",
            format!("Budget revision {revision} does not match expected revision {expected}"),
        ));
    }
    let allocation = &current["declaration"]["allocation"];
    let unit = text(&allocation["unit"]);
    let amount = cmd["amount"].as_f64().expect("checked positive amount");
    let prior = allocation["amount"]
        .as_f64()
        .ok_or_else(|| internal("Invalid allocation"))?;
    let adjusted = if direction == "extend" {
        prior + amount
    } else {
        prior - amount
    };
    let reason = if !adjusted.is_finite() {
        Some("Invalid input: expected number, received Infinity")
    } else if adjusted <= 0. {
        Some("Too small: expected number to be >0")
    } else if unit == "percent" && adjusted > 100. {
        Some("percent budget allocation cannot exceed 100")
    } else {
        None
    };
    if let Some(reason) = reason {
        let amount = jsjson::stringify(&cmd["amount"]).map_err(internal)?;
        return Err(RpcError::new(
            "BUDGET_ADJUSTMENT_INVALID",
            format!("Cannot {direction} {unit} budget by {amount}: ✖ {reason}\n  → at amount"),
        ));
    }
    let now = timestamp();
    let mut budget = current.clone();
    budget["declaration"]["allocation"]["amount"] = jsjson::number(adjusted);
    budget["revision"] = (revision + 1).into();
    budget["updatedAt"] = now.clone().into();
    refresh(&mut budget, text(&subject["origin"]["createdAt"]), &now);
    let mut updated = subject.clone();
    updated["budget"] = budget.clone();
    updated["updatedAt"] = now.into();
    let result = json!({"mutationId":mutation,"operation":OP,"subjectId":id,"revision":revision+1,
        "changed":true,"idempotentReplay":false,"budget":budget});
    let uuid = || Uuid::new_v4().to_string();
    let lease = &subject["lease"];
    let mut audit = json!({"auditId":uuid(),"mutationId":mutation,"operation":OP,"subjectId":id,
        "actor":{"controllerId":"cyberdeck-broker","familyId":"cyberdeck-broker","scope":{"kind":"fleet","scopeId":"local-broker"}},
        "occurredAt":timestamp(),"priorLeaseState":lease["state"],"newLeaseState":lease["state"],
        "reason":cmd["reason"],"outcome":direction.to_ascii_uppercase()});
    if let Some(controller) = lease.get("controller") {
        audit["priorController"] = controller.clone();
        audit["newController"] = controller.clone();
    }
    let receipt = json!({"mutationId":mutation,"operation":OP,"recordedAt":timestamp(),"requestHash":hash,"result":result});
    journal.append(json!({"schemaVersion":1,"recordType":"worker-coordination.transaction",
        "transactionId":uuid(),"persistedAt":timestamp(),"subjects":[updated],"audits":[audit],"receipts":[receipt]})).map_err(journal_error)?;
    Ok(result)
}

fn refresh(budget: &mut Value, started: &str, now: &str) {
    let unit = text(&budget["declaration"]["allocation"]["unit"]);
    let measured = &budget["measurement"];
    let amount = (measured["status"] == "known" && measured["unit"] == unit)
        .then(|| measured["amount"].as_f64())
        .flatten();
    let amount = if unit == "wall-clock-ms" {
        let elapsed = jsjson::date_parse_ms(now)
            .zip(jsjson::date_parse_ms(started))
            .map_or(0, |(now, then)| now - then);
        let value = amount.unwrap_or(0.).max(elapsed as f64);
        budget["measurement"] = json!({"status":"known","unit":"wall-clock-ms","amount":jsjson::number(value),
            "source":"wall-clock","quality":"approximate","observedAt":now,"staleAfterMs":10000});
        Some(value)
    } else {
        amount
    };
    let declaration = &budget["declaration"];
    let ratio = amount.unwrap_or_default()
        / declaration["allocation"]["amount"]
            .as_f64()
            .expect("checked allocation");
    let state = if ratio >= 1. {
        "hard-reached"
    } else if ratio
        >= declaration["policy"]["softLimitRatio"]
            .as_f64()
            .unwrap_or(0.8)
    {
        "soft-pending"
    } else {
        budget["enforcement"] = json!({"state":"active"});
        return;
    };
    budget["enforcement"] = json!({"state":state,"revision":budget["revision"],"reachedAt":now});
}

#[test]
fn adjustment_recomputes_thresholds_and_preserves_a_wall_clock_floor() {
    let start = "2026-12-01T10:00:00.000Z";
    let now = "2026-12-01T10:00:01.000Z";
    let mut budget = json!({"revision":4,
        "declaration":{"allocation":{"amount":2000,"unit":"wall-clock-ms"},"policy":{"softLimitRatio":0.75}},
        "measurement":{"status":"known","unit":"wall-clock-ms","amount":1500},
        "enforcement":{"state":"hard-stop-requested","revision":3}});
    refresh(&mut budget, start, now);
    assert_eq!(budget["measurement"]["amount"], 1500);
    assert_eq!(
        budget["enforcement"],
        json!({"state":"soft-pending","revision":4,"reachedAt":now})
    );
    refresh(&mut budget, start, "2026-12-01T10:00:02.000Z");
    assert_eq!(budget["measurement"]["amount"], 2000);
    assert_eq!(budget["enforcement"]["state"], "hard-reached");
    budget["declaration"]["allocation"]["unit"] = "tokens".into();
    refresh(&mut budget, start, now);
    assert_eq!(budget["enforcement"], json!({"state":"active"}));
}
