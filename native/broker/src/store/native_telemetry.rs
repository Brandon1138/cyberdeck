//! Model and usage fields are provider observations. Never fill from launch
//! parameters or turn missing usage into zero.
use super::wire;
use serde_json::{Value, json};

pub(super) fn model(frame: &Value, codex: bool) -> Option<Value> {
    let (model, effort) = if codex && frame["type"] == "turn_context" {
        (&frame["payload"]["model"], &frame["payload"]["effort"])
    } else if !codex
        && frame["type"] == "assistant"
        && frame["isMeta"] != true
        && frame["isSidechain"] != true
    {
        (&frame["message"]["model"], &frame["effort"])
    } else {
        return None;
    };
    let text = wire::trim(model.as_str()?);
    if text.is_empty() {
        return None;
    }
    let mut row = json!({"model":text});
    if matches!(
        effort.as_str(),
        Some("low" | "medium" | "high" | "xhigh" | "max" | "ultra")
    ) {
        row["effort"] = effort.clone();
    }
    if frame["timestamp"].is_string() {
        row["observedAt"] = frame["timestamp"].clone();
    }
    Some(row)
}

fn nonnegative(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| *n >= 0.0)
}
fn numeric(n: f64) -> Value {
    if n.fract() == 0.0 && n <= 9_007_199_254_740_991.0 {
        Value::from(n as u64)
    } else {
        Value::from(n)
    }
}
struct Rate {
    label: String,
    used: f64,
    minutes: Option<f64>,
}
fn collect(v: &Value, label: &str, out: &mut Vec<Rate>) {
    if let Some(items) = v.as_array() {
        for (i, item) in items.iter().enumerate() {
            collect(item, &format!("{label}.{i}"), out);
        }
    } else if let Some(fields) = v.as_object() {
        let get = |a: &str, b: &str| nonnegative(if v[a].is_null() { &v[b] } else { &v[a] });
        if let Some(used) = get("used_percent", "usedPercent").filter(|n| *n <= 100.0) {
            out.push(Rate {
                label: label.to_lowercase(),
                used,
                minutes: get("window_minutes", "windowMinutes"),
            });
        }
        for (k, item) in fields {
            collect(item, &format!("{label}.{k}"), out);
        }
    }
}
fn select(rates: &[Rate], weekly: bool) -> Option<&Rate> {
    let named = |r: &Rate| {
        if weekly {
            r.label.contains("secondary") || r.label.contains("week")
        } else {
            r.label.contains("primary") || r.label.contains("session")
        }
    };
    let has_named = rates.iter().any(named);
    let minutes = |r: &Rate| {
        if weekly {
            -r.minutes.unwrap_or_default()
        } else {
            r.minutes.unwrap_or(9_007_199_254_740_991.0)
        }
    };
    rates
        .iter()
        .filter(|r| {
            if has_named {
                named(r)
            } else {
                r.minutes.is_some() || rates.len() == 1
            }
        })
        .min_by(|a, b| minutes(a).total_cmp(&minutes(b)))
}

pub(super) fn observe(frame: &Value, now: &str, weekly: &mut Value, session: &mut Value) {
    let payload = &frame["payload"];
    let info = &payload["info"];
    if frame["type"] != "event_msg" || payload["type"] != "token_count" || !info.is_object() {
        return;
    }
    let at = frame["timestamp"].as_str().unwrap_or(now);
    let usage = &info["total_token_usage"];
    let total = nonnegative(&usage["total_tokens"]).or_else(|| {
        let input = nonnegative(&usage["input_tokens"]);
        let output = nonnegative(&usage["output_tokens"]);
        (input.is_some() || output.is_some())
            .then(|| input.unwrap_or_default() + output.unwrap_or_default())
    });
    let mut rates = Vec::new();
    for row in [payload, info] {
        collect(&row["rate_limits"], "rate_limits", &mut rates);
    }
    for (window, target) in [("weekly", weekly), ("session", session)] {
        if let Some(total) = total {
            target["totalTokens"] = numeric(total);
            target["tokenObservedAt"] = at.into();
        }
        if let Some(rate) = select(&rates, window == "weekly") {
            target["providerUsage"] = json!({"window":window,"usedPercent":numeric(rate.used),
                "remainingPercent":numeric(100.0-rate.used),"observedAt":at});
        }
    }
}
