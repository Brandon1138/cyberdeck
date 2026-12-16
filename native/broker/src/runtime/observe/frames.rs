use super::{list, native_telemetry, text, wire::trim};
use crate::{jsjson, store::jobs::iso};
use serde_json::{Value, json};

#[derive(Clone, Copy, Default)]
pub enum BudgetWindow {
    Weekly,
    #[default]
    Session,
}

/// Cursor and Antigravity must omit observedModel. Fleet marks their
/// launch model with `~` in threadIdentity, never in the stored model ID.
pub fn observed_model(provider: &str, line: &str) -> Option<Value> {
    let codex = match provider {
        "claude" => false,
        "codex" => true,
        _ => return None,
    };
    native_telemetry::model(&*jsjson::document(line).ok()?, codex)
}

pub fn codex_budget_telemetry(line: &str, window: BudgetWindow, now: &str) -> Option<Value> {
    let frame = jsjson::document(line).ok()?;
    let (mut weekly, mut session) = (Value::Null, Value::Null);
    native_telemetry::observe(&frame, now, &mut weekly, &mut session);
    let result = match window {
        BudgetWindow::Weekly => weekly,
        BudgetWindow::Session => session,
    };
    (!result.is_null()).then_some(result)
}

pub fn native_timestamp(v: &Value) -> Option<String> {
    let s = v.as_str()?;
    let bytes = s.as_bytes().get(..11)?;
    if !bytes.iter().enumerate().all(|(i, b)| match i {
        4 | 7 => *b == b'-',
        10 => *b == b'T',
        _ => b.is_ascii_digit(),
    }) {
        return None;
    }
    Some(iso(jsjson::date_parse_ms(s)?))
}

const CLEAR: &str = "<command-name>/clear</command-name>";
pub fn is_claude_clear_line(line: &str) -> bool {
    line.contains(CLEAR) && jsjson::document(line).is_ok_and(|f| is_claude_clear_frame(&f))
}

// P2-MERGE(store): candidate shared frame predicate with native_transcript::clear.
// Compare only as much as the marker, even if a tool pasted a large transcript.
pub fn is_claude_clear_frame(frame: &Value) -> bool {
    if frame["type"] != "user" || frame.get("toolUseResult").is_some() {
        return false;
    }
    let body = &frame["message"]["content"];
    if let Some(s) = body.as_str() {
        return trim(s).starts_with(CLEAR);
    }
    let mut remaining = CLEAR;
    for s in list(body).iter().filter_map(|b| b["text"].as_str()) {
        let s = if remaining == CLEAR {
            s.trim_start_matches(super::space)
        } else {
            s
        };
        if s.starts_with(remaining) {
            return true;
        }
        let Some(rest) = remaining.strip_prefix(s) else {
            return false;
        };
        remaining = rest;
    }
    false
}

// One extraction for continuity evidence (including injected instructions)
// and Fleet preview (only conversation roles, trimmed, without envelopes).
pub fn transcript_message(provider: &str, frame: &Value, continuity: bool) -> Option<Value> {
    let codex = provider == "codex";
    let block = if codex {
        &frame["payload"]
    } else {
        &frame["message"]
    };
    if (continuity || !codex) && frame["isSidechain"] == true {
        return None;
    }
    let (role, content) = match (provider, text(&frame["type"])) {
        ("codex", "event_msg") => match text(&block["type"]) {
            "task_complete" => ("assistant", &block["last_agent_message"]),
            "user_message" => ("user", &block["message"]),
            "agent_message" => ("assistant", &block["message"]),
            _ => return None,
        },
        ("codex", "response_item") if block["type"] == "message" => {
            (block["role"].as_str()?, &block["content"])
        }
        ("claude", "user" | "assistant") if continuity || frame["isMeta"] != true => {
            (block["role"].as_str()?, &block["content"])
        }
        _ => return None,
    };
    if !(matches!(role, "assistant" | "user")
        || continuity && matches!(role, "developer" | "system"))
    {
        return None;
    }
    let joined;
    let raw = if let Some(s) = content.as_str() {
        s
    } else {
        if !continuity && frame["type"] == "event_msg" {
            return None;
        }
        joined = list(content)
            .iter()
            .filter_map(|b| {
                let kind = text(&b["type"]);
                let allowed = match kind {
                    "input_text" | "output_text" => continuity || codex,
                    "text" => continuity || !codex,
                    _ => false,
                };
                b["text"].as_str().filter(|s| allowed && !s.is_empty())
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        &joined
    };
    let clean = trim(raw);
    if clean.is_empty()
        || (!continuity
            && role == "user"
            && [
                "<command-",
                "<local-command",
                "<bash-",
                "<system-reminder",
                "<environment_context",
                "<user_instructions",
            ]
            .iter()
            .any(|prefix| clean.starts_with(prefix)))
    {
        return None;
    }
    let mut out = json!({"role":role,"text":if continuity {raw} else {clean}});
    if frame["timestamp"].is_string() {
        out["occurredAt"] = frame["timestamp"].clone();
    }
    Some(out)
}
