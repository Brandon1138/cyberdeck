//! Model and usage fields are provider observations. Never fill from launch
//! parameters or turn missing usage into zero.
use super::wire;
use crate::jsjson::number as numeric;
use serde_json::{Value, json};
use std::{fs, path::Path};

const EFFORTS: &[&str] = &[
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

pub fn antigravity_model(frame: &Value) -> Option<Value> {
    if frame["type"] != "PLANNER_RESPONSE" || frame["source"] != "MODEL" {
        return None;
    }
    let text = wire::trim(frame["model"].as_str()?);
    if text.is_empty() {
        return None;
    }
    let mut row = json!({"model": text});
    let explicit = frame["effort"].as_str().filter(|e| EFFORTS.contains(e));
    let slug = text
        .rsplit_once('-')
        .map(|(_, suffix)| suffix)
        .filter(|e| EFFORTS.contains(e));
    if let Some(effort) = explicit.or(slug) {
        row["effort"] = effort.into();
    }
    if frame["created_at"].is_string() {
        row["observedAt"] = frame["created_at"].clone();
    }
    Some(row)
}

pub fn read_antigravity_observed_model(
    state_root: &Path,
    session_id: &str,
    cwd: &str,
) -> Option<Value> {
    if session_id.is_empty() || session_id.contains('/') || matches!(session_id, "." | "..") {
        return None;
    }
    let dir = state_root.join("threads/antigravity-conversations");
    let body = fs::read_to_string(dir.join(format!("{session_id}.json"))).ok()?;
    let binding = crate::jsjson::document(&body).ok()?;
    if binding["sessionId"].as_str() != Some(session_id) || binding["cwd"].as_str() != Some(cwd) {
        return None;
    }
    let transcript = binding["transcriptPath"]
        .as_str()
        .filter(|s| !s.is_empty())?;
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Ok(other_body) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(other) = crate::jsjson::document(&other_body) else {
            continue;
        };
        if other["sessionId"].as_str() != Some(session_id)
            && other["transcriptPath"].as_str() == Some(transcript)
        {
            return None;
        }
    }
    let mut observed = None;
    let _ = super::complete_jsonl_lines(Path::new(transcript), |line, _| {
        if let Ok(frame) = crate::jsjson::document(line)
            && let Some(found) = antigravity_model(&frame)
        {
            observed = Some(found);
        }
        Ok(())
    });
    observed
}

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
        Some("low" | "medium" | "high" | "xhigh" | "max" | "ultra" | "persistent")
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
struct Rate {
    weekly: bool,
    session: bool,
    used: f64,
    minutes: Option<f64>,
}

// Track the two path predicates, not one growing string per nested value.
fn collect(v: &Value, out: &mut Vec<Rate>) {
    let mut pending = vec![(v, false, false)];
    while let Some((v, weekly, session)) = pending.pop() {
        if let Some(items) = v.as_array() {
            pending.extend(items.iter().rev().map(|item| (item, weekly, session)));
        } else if let Some(fields) = v.as_object() {
            let get = |a: &str, b: &str| nonnegative(if v[a].is_null() { &v[b] } else { &v[a] });
            if let Some(used) = get("used_percent", "usedPercent").filter(|n| *n <= 100.0) {
                out.push(Rate {
                    weekly,
                    session,
                    used,
                    minutes: get("window_minutes", "windowMinutes"),
                });
            }
            for (key, item) in fields.iter().rev() {
                let name = key.to_lowercase();
                pending.push((
                    item,
                    weekly || name.contains("secondary") || name.contains("week"),
                    session || name.contains("primary") || name.contains("session"),
                ));
            }
        }
    }
}
fn select(rates: &[Rate], weekly: bool) -> Option<&Rate> {
    let named = |r: &Rate| if weekly { r.weekly } else { r.session };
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
        collect(&row["rate_limits"], &mut rates);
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
