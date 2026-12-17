//! Keep store-private wire parsing behind the store boundary.
use super::{Value, native_telemetry};

pub(crate) fn model(frame: &Value, codex: bool) -> Option<Value> {
    native_telemetry::model(frame, codex)
}

pub(crate) fn observe(frame: &Value, now: &str, weekly: &mut Value, session: &mut Value) {
    native_telemetry::observe(frame, now, weekly, session)
}

pub(crate) const CLEAR: &str = "<command-name>/clear</command-name>";
// Compare only as much as the marker, even if a tool pasted a large transcript.
pub fn is_claude_clear_frame(frame: &Value) -> bool {
    if frame["type"] != "user" || frame.get("toolUseResult").is_some() {
        return false;
    }
    let body = &frame["message"]["content"];
    if let Some(s) = body.as_str() {
        return super::wire::trim(s).starts_with(CLEAR);
    }
    let mut remaining = CLEAR;
    for s in body
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b["text"].as_str())
    {
        let s = if remaining == CLEAR {
            s.trim_start_matches(|c: char| c == '\u{feff}' || c.is_whitespace() && c != '\u{85}')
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
