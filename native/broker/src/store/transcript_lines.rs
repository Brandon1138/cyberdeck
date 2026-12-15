//! Provider frame helpers. No discovery, daemon calls, or authority to
//! follow provider paths. Callers must supply an already attributed source.
use super::{Result, files, lines, list, wire};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use time::{Duration, OffsetDateTime};

pub fn visit_lines(path: &Path, mut visit: impl FnMut(&str) -> Result<bool>) -> Result<()> {
    let Some(file) = files::optional(File::open(path))? else {
        return Ok(());
    };
    for line in BufReader::with_capacity(65536, file).split(b'\n') {
        let bytes = line?;
        for part in bytes.split(|&b| b == b'\r') {
            let text = String::from_utf8_lossy(part);
            if !wire::trim(&text).is_empty() && !visit(&text)? {
                return Ok(());
            }
        }
    }
    Ok(())
}
pub fn read_complete_lines_from_offset(
    path: &Path,
    offset: u64,
    mut visit: impl FnMut(&str) -> Result<()>,
) -> Result<u64> {
    let Some(file) = files::optional(File::open(path))? else {
        return Ok(offset);
    };
    Ok(lines::committed_file_lines(
        &file,
        offset,
        None,
        |_| {},
        |line, _, _| visit(line.strip_suffix('\r').unwrap_or(line)),
        |_| Ok(()),
    )?
    .committed_bytes)
}
pub fn claude_project_slug(cwd: &str) -> String {
    crate::jsjson::node_utf8(cwd)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}
pub fn candidate_day_directories(root: &Path, timestamp_ms: i64) -> Vec<PathBuf> {
    let Ok(day) = OffsetDateTime::from_unix_timestamp_nanos(i128::from(timestamp_ms) * 1_000_000)
    else {
        return Vec::new();
    };
    [-1, 0, 1]
        .into_iter()
        .filter_map(|n| day.checked_add(Duration::days(n)))
        .map(|d| {
            root.join(format!(
                "{}/{:02}/{:02}",
                d.year(),
                u8::from(d.month()),
                d.day()
            ))
        })
        .collect()
}
pub fn read_codex_metadata(path: &Path) -> Result<Option<Value>> {
    let mut result = None;
    visit_lines(path, |line| {
        if let Ok(frame) = crate::jsjson::document(line) {
            let p = &frame["payload"];
            if frame["type"] == "session_meta"
                && p["originator"] == "codex-tui"
                && p["source"].get("subagent").is_none()
                && ["id", "timestamp", "cwd"].iter().all(|k| p[k].is_string())
            {
                result = Some(json!({"id":p["id"],"timestamp":p["timestamp"],"cwd":p["cwd"]}));
            }
        }
        Ok(false)
    })?;
    Ok(result)
}
pub fn codex_launch_fingerprint(text: &str) -> String {
    wire::digest(crate::jsjson::node_utf8(wire::trim(text)).as_bytes())
}
fn matches(value: &Value, identity: &Value) -> bool {
    crate::jsjson::walk(value)
        .filter_map(Value::as_str)
        .any(|s| {
            identity["text"]
                .as_str()
                .is_some_and(|t| wire::trim(t) == wire::trim(s))
                || identity["textHash"]
                    .as_str()
                    .is_some_and(|h| codex_launch_fingerprint(s) == h)
                || crate::jsjson::node_utf8(s)
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                    .any(|part| identity["id"] == part)
        })
}
pub fn codex_launch_matches(path: &Path, identity: &Value) -> Result<bool> {
    let mut matched = false;
    let mut context = false;
    visit_lines(path, |line| {
        let Ok(frame) = crate::jsjson::document(line) else {
            return Ok(true);
        };
        let p = &frame["payload"];
        match frame["type"].as_str() {
            Some("turn_context") if !context => {
                context = true;
                matched = matches(&p["developer_instructions"], identity)
                    || matches(&p["user_instructions"], identity);
            }
            Some("event_msg") if p["type"] == "user_message" => {
                matched = matches(&p["message"], identity);
                return Ok(false);
            }
            Some("response_item") if context && p["type"] == "message" && p["role"] == "user" => {
                let text = list(p, "content")
                    .iter()
                    .filter(|v| v["type"] == "input_text")
                    .filter_map(|v| v["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                matched = p["content"].is_array() && matches(&Value::from(text), identity);
                return Ok(false);
            }
            Some("response_item")
                if p["role"] == "assistant"
                    || p["type"] == "function_call"
                    || p["type"] == "custom_tool_call" =>
            {
                return Ok(false);
            }
            Some("event_msg") if p["type"] == "task_complete" => return Ok(false),
            _ => {}
        }
        Ok(!matched)
    })?;
    Ok(matched)
}

fn claude_turn(f: &Value, now: &str) -> Option<Value> {
    let m = &f["message"];
    if f["type"] != "assistant" || m["role"] != "assistant" || m["stop_reason"] != "end_turn" {
        return None;
    }
    let text = list(m, "content")
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let id = m["id"].as_str().or(f["uuid"].as_str())?;
    let text = wire::trim(&text);
    if text.is_empty() {
        return None;
    }
    Some(json!({"id":id,"occurredAt":f["timestamp"].as_str().unwrap_or(now),"text":text}))
}
pub fn parse_claude_turn(line: &str, now: &str) -> Option<Value> {
    claude_turn(&*crate::jsjson::document(line).ok()?, now)
}
pub fn parse_codex_turn(line: &str, now: &str) -> Option<Value> {
    let frame = crate::jsjson::document(line).ok()?;
    let p = &frame["payload"];
    if frame["type"] != "event_msg"
        || p["type"] != "task_complete"
        || p["turn_id"].as_str()?.is_empty()
        || !p["last_agent_message"].is_null() && !p["last_agent_message"].is_string()
    {
        return None;
    }
    let at = frame["timestamp"].as_str();
    Some(
        json!({"id":p["turn_id"],"occurredAt":at.unwrap_or(now),"text":p["last_agent_message"].as_str().unwrap_or_default(),
        "data":{"nativeTimestampKnown":at.and_then(wire::millis).is_some()}}),
    )
}
pub fn parse_native_activity(
    provider: &str,
    line: &str,
    offset: u64,
    completed: &[Value],
) -> Option<Value> {
    let f = crate::jsjson::document(line).ok()?;
    if f["isSidechain"] == true || f["isMeta"] == true {
        return None;
    }
    let p = &f["payload"];
    let (state, kind) = match provider {
        "codex" if f["type"] == "event_msg" && p["type"] == "task_started" => {
            ("working", "task_started")
        }
        "codex" if f["type"] == "event_msg" && p["type"] == "turn_aborted" => {
            ("idle", "turn_aborted")
        }
        "codex" if !completed.is_empty() => ("idle", "task_complete"),
        "claude" if !completed.is_empty() => ("idle", "turn_duration"),
        "claude"
            if matches!(f["type"].as_str(), Some("assistant" | "user"))
                && f["message"]["role"] == f["type"] =>
        {
            ("working", f["type"].as_str()?)
        }
        _ => return None,
    };
    let turn = p["turn_id"].as_str();
    let mut evidence = if kind == "turn_duration" {
        json!({"id":completed.last()?["id"]})
    } else {
        let id = f["uuid"].as_str().map(str::to_owned).unwrap_or_else(|| {
            format!(
                "{kind}:{}",
                turn.map(str::to_owned)
                    .unwrap_or_else(|| offset.to_string())
            )
        });
        json!({"id":id, "kind":kind})
    };
    if let Some(at) = f["timestamp"].as_str() {
        evidence["occurredAt"] = at.into();
    }
    if kind == "turn_duration" {
        evidence["kind"] = kind.into();
    } else if let Some(t) = turn {
        evidence["providerTurnId"] = t.into();
    }
    Some(json!({"state":state,"evidence":evidence}))
}
pub fn parse_codex_abort(line: &str, offset: u64, now: &str) -> Option<Value> {
    let activity = parse_native_activity("codex", line, offset, &[])?;
    let e = &activity["evidence"];
    if e["kind"] != "turn_aborted" {
        return None;
    }
    let at = e["occurredAt"]
        .as_str()
        .filter(|s| wire::millis(s).is_some());
    let id = e["providerTurnId"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("aborted:{}", e["id"].as_str().unwrap_or_default()));
    Some(
        json!({"id":id,"occurredAt":at.unwrap_or(now),"text":"Provider turn was cancelled",
        "data":{"outcome":"cancelled","nativeActivityId":e["id"],"nativeTimestampKnown":at.is_some()}}),
    )
}

/// Claude end_turn is only a candidate until a turn_duration closes it.
/// Out-of-order stop markers wait for a matching assistant frame.
#[derive(Default)]
pub struct ClaudeTurnStops {
    candidates: IndexMap<String, Value>,
    textless: BTreeSet<String>,
    stops: IndexMap<String, String>,
    closed: String,
}
impl ClaudeTurnStops {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn observe(&mut self, line: &str, now: &str) -> Vec<Value> {
        let Ok(f) = crate::jsjson::document(line) else {
            return Vec::new();
        };
        if f["isSidechain"] == true {
            return Vec::new();
        }
        let ts = f["timestamp"]
            .as_str()
            .filter(|s| *s > self.closed.as_str());
        if let Some(turn) =
            claude_turn(&f, now).filter(|t| t["occurredAt"].as_str() > Some(&self.closed))
        {
            self.candidates
                .insert(turn["id"].as_str().unwrap_or_default().into(), turn);
        } else if f["type"] == "assistant"
            && f["message"]["role"] == "assistant"
            && f["message"]["content"].is_array()
            && let Some(at) = ts
        {
            self.textless.insert(at.into());
        }
        if f["type"] == "system"
            && f["subtype"] == "turn_duration"
            && let Some(at) = ts
        {
            self.stops
                .insert(f["uuid"].as_str().unwrap_or(at).into(), at.into());
        }
        let mut turns = Vec::new();
        while let Some((id, at)) = self.stops.iter().min_by_key(|(_, time)| *time) {
            let (id, at) = (id.clone(), at.clone());
            if at <= self.closed {
                self.stops.shift_remove(&id);
                continue;
            }
            let last = self
                .candidates
                .values()
                .filter(|v| v["occurredAt"].as_str() <= Some(&at))
                .max_by_key(|v| (v["occurredAt"].as_str(), v["id"].as_str()));
            if last.is_none() && self.textless.first().is_none_or(|t| t > &at) {
                break;
            }
            let mut turn = last
                .cloned()
                .unwrap_or_else(|| json!({"id":format!("stop:{id}"),"text":""}));
            turn["occurredAt"] = at.clone().into();
            turns.push(turn);
            self.closed = at;
            self.stops.shift_remove(&id);
            self.candidates
                .retain(|_, t| t["occurredAt"].as_str() > Some(&self.closed));
            self.textless.retain(|t| t > &self.closed);
        }
        turns
    }
}
