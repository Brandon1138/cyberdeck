use super::{Result, Sessions, millis, number, text, timestamp};
use serde_json::{Value, json};

fn truncate(value: &str, max: usize) -> String {
    if value.encode_utf16().count() <= max {
        return value.to_owned();
    }
    let mut prefix = value.encode_utf16().take(max - 1).collect::<Vec<_>>();
    prefix.push('…' as u16);
    String::from_utf16_lossy(&prefix)
}

fn normalized(v: &Value) -> Option<String> {
    let v = text(v).trim();
    (!v.is_empty()).then(|| truncate(v, 256))
}

fn model(r: &Value) -> Value {
    if let Some(obs) = r.get("observedModel") {
        json!({"value":obs["model"],"effort":obs["effort"],"provenance":"observed","observedAt":obs["observedAt"]})
    } else if let Some(launch) = normalized(&r["model"]) {
        json!({"value":launch,"effort":r["effort"],"provenance":"launch","observedAt":null})
    } else {
        json!({"value":null,"effort":null,"provenance":"unknown","observedAt":null})
    }
}

pub(super) fn snapshot(sessions: &Sessions, cursor: u64) -> Result<Value> {
    let custody = sessions.custody()?;
    let generated = Value::String(timestamp());
    let mut workers = Vec::new();
    for (id, session) in &sessions.catalog {
        let r = &session.record;
        if r["kind"] == "orchestrator" {
            continue;
        }
        let parent = r["parentSessionId"].as_str().map(|p| {
            let kind = sessions
                .record(p)
                .map_or("unknown", |row| row["kind"].as_str().unwrap_or("worker"));
            json!({"sessionId": p, "kind": kind})
        });
        let name = ["name", "role"]
            .into_iter()
            .map(|key| text(&r[key]).trim())
            .find(|v| !v.is_empty())
            .unwrap_or("Untitled worker");
        let truth = &session.truth;
        let terminal = truth["terminal"] == true;
        let end = if terminal {
            &r["updatedAt"]
        } else {
            &generated
        };
        let elapsed =
            (millis(end).unwrap_or_default() - millis(&r["createdAt"]).unwrap_or_default()).max(0);
        let budget = custody
            .budgets
            .get(id)
            .map(|b| budget_view(b, elapsed, end, &generated));
        workers.push(json!({
            "schemaVersion": 1, "sessionId": id, "parent": parent,
            "provider": r["provider"], "role": normalized(&r["role"]),
            "model": model(r), "taskSummary": truncate(name, 240),
            "lifecycle": {
                "state": truth["state"], "terminal": terminal, "executionState": r["executionState"],
                "detail": truncate(text(&truth["detail"]), 1024), "startedAt": r["createdAt"],
                "endedAt": terminal.then_some(end), "elapsedMs": elapsed
            },
            "budget": budget,
            "commands": {
                "inspect": true, "stop": !terminal, "extendBudget": budget.is_some(),
                "reduceBudget": !terminal && budget.is_some(), "pause": false, "resume": false, "open": false
            }
        }));
    }
    let mut result = json!({"schemaVersion":1,"cursor":cursor,"generatedAt":generated});
    result["workers"] = Value::Array(workers);
    Ok(result)
}

fn freshness(v: &Value, now: &Value) -> &'static str {
    if millis(now).unwrap_or_default() - millis(&v["observedAt"]).unwrap_or_default()
        >= number(&v["staleAfterMs"]) as i64
    {
        "stale"
    } else {
        "fresh"
    }
}

fn budget_view(b: &Value, elapsed: i64, at: &Value, now: &Value) -> Value {
    let declaration = &b["declaration"];
    let allocation = &declaration["allocation"];
    let unit = text(&allocation["unit"]);
    let amount = allocation["amount"].as_f64().unwrap_or_default();
    let policy = &declaration["policy"];
    let mut m = b["measurement"].clone();
    if unit == "wall-clock-ms" {
        let floor = if m["status"] == "known" && m["unit"] == unit {
            m["amount"].as_f64().unwrap_or_default()
        } else {
            0.0
        };
        m = json!({"status":"known","unit":unit,"source":"wall-clock","quality":"approximate",
            "amount":floor.max(elapsed as f64),"observedAt":at,"staleAfterMs":10000});
    }
    let known = m["status"] == "known";
    let measured = known && m["unit"] == unit;
    let consumed = measured.then(|| m["amount"].as_f64().unwrap_or_default());
    let measurement = if known {
        let reason = (!measured).then(|| {
            format!(
                "Measurement unit {} does not match allocation unit {unit}",
                text(&m["unit"])
            )
        });
        json!({"source":m["source"],"accuracy":m["quality"],"observedAt":m["observedAt"],
            "freshness":freshness(&m,now),"reason":reason})
    } else {
        json!({"source":"unavailable","accuracy":"unknown","observedAt":m["observedAt"],
            "freshness":"unknown","reason":m["reason"]})
    };
    let p = &b["providerRemaining"];
    let remaining = if p["status"] == "available" {
        json!({"amount":p["amount"],"unit":p["unit"],"observedAt":p["observedAt"],
            "freshness":freshness(p,now),"accuracy":p["quality"],"reason":null})
    } else {
        json!({"amount":null,"unit":null,"observedAt":null,"freshness":"unknown","accuracy":"unknown",
            "reason":p["reason"].as_str().unwrap_or("Provider-wide remaining usage is unavailable")})
    };
    let e = &b["enforcement"];
    let state = text(&e["state"]);
    let soft = matches!(state, "soft-pending" | "soft-notified");
    let hard = matches!(state, "hard-reached" | "hard-stop-requested");
    let action = match state {
        "soft-notified" => &e["notifiedAt"],
        "hard-stop-requested" => &e["stopRequestedAt"],
        _ => &Value::Null,
    };
    json!({
        "revision":b["revision"],"resource":declaration["resource"],"unit":unit,"allocatedAmount":allocation["amount"],
        "consumedAmount":consumed,"remainingAmount":consumed.map(|n|(amount-n).max(0.0)),
        "measurement":measurement,"providerRemaining":remaining,
        "policy":{
            "softLimit":{"thresholdAmount":amount*policy["softLimitRatio"].as_f64().unwrap_or(0.8),
                "action":"wrap-up","triggeredAt":soft.then_some(&e["reachedAt"])},
            "hardLimit":{"thresholdAmount":amount,"action":"stop","triggeredAt":hard.then_some(&e["reachedAt"])}
        },
        "enforcement":{"state":state,"revision":(state!="active").then_some(&e["revision"]),
            "reachedAt":(state!="active").then_some(&e["reachedAt"]),"actionAt":action}
    })
}
