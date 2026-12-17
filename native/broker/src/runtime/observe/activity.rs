use super::{source::FRAME, *};
use crate::{
    jsjson,
    store::{AgentActivityStore, jobs::Sources},
};
use serde_json::json;
use sha2::{Digest, Sha256};

/// An append returns only after the activity journal is durable.
pub trait AgentActivityPort {
    fn append(&mut self, input: Value) -> Result<()>;
    fn read(&mut self, run: &str, after: u64, limit: usize) -> Result<Vec<Value>>;
}

impl AgentActivityPort for crate::store::ActivityRecorder {
    fn append(&mut self, input: Value) -> Result<()> {
        match self {
            Self::Available(store) => store.append(input),
            Self::Disabled { .. } => self.capture_projection(input).map(drop),
        }
    }
    fn read(&mut self, run: &str, after: u64, limit: usize) -> Result<Vec<Value>> {
        match self {
            Self::Available(store) => store.read(run, after, limit),
            Self::Disabled { .. } => Ok(Vec::new()),
        }
    }
}

impl AgentActivityPort for AgentActivityStore {
    fn append(&mut self, input: Value) -> Result<()> {
        // capture_projection's duplicate shortcut only checks a non-coordination
        // source key. TS append also compares the retained attribution.
        match self.source_status(&input)? {
            None => {
                self.capture_projection(input)?;
                Ok(())
            }
            Some("retired") => Err(StoreError::Invalid("ACTIVITY_SOURCE_RETIRED")),
            Some(_) => {
                let mut after = 0;
                loop {
                    let page = self.read(text(&input["runId"]), after, 1000)?;
                    if let Some(old) = page.iter().find(|r| r["sourceKey"] == input["sourceKey"]) {
                        return check(
                            ["sessionId", "instructionId", "kind", "sourceHash"]
                                .iter()
                                .all(|k| old.get(*k) == input.get(*k)),
                            "ACTIVITY_ATTRIBUTION_CONFLICT",
                        );
                    }
                    check(page.len() == 1000, "ACTIVITY_ATTRIBUTION_CONFLICT")?;
                    after = index(&page[999]["sequence"]);
                }
            }
        }
    }
    fn read(&mut self, run: &str, after: u64, limit: usize) -> Result<Vec<Value>> {
        self.read(run, after, limit)
    }
}

pub(super) fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(jsjson::node_utf8(value).as_bytes()))
}

pub fn activity_identity(value: &str) -> String {
    let h = digest(value);
    format!(
        "{}-{}-5{}-a{}-{}",
        &h[..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    )
}

pub fn attribution_key(attribution: &Value) -> Result<String> {
    let fields = attribution
        .as_object()
        .ok_or(StoreError::Invalid("ACTIVITY_ATTRIBUTION_CONFLICT"))?;
    let mut keys = fields
        .keys()
        .filter(|k| *k != "providerTurnId")
        .collect::<Vec<_>>();
    keys.sort_by(|a, b| jsjson::locale_compare(a, b));
    let mut stable = json!({});
    for key in keys {
        stable[key] = fields[key].clone();
    }
    Ok(jsjson::stringify(&stable)?)
}

fn gap(reason: &str) -> Value {
    json!({"kind":"capture.gap","gap":reason})
}

fn frame(kind: &str, call: &Value, turn: &Value, at: &Option<String>) -> Value {
    if kind != "provider.response" && !call.is_string() {
        return gap("unknown-frame");
    }
    let mut f = json!({"kind":kind});
    if call.is_string() {
        f["toolCallId"] = call.clone();
    }
    if turn.is_string() {
        f["providerTurnId"] = turn.clone();
    }
    if let Some(t) = at {
        f["occurredAt"] = t.clone().into();
    }
    f
}

pub fn claude_activity(value: &Value) -> Vec<Value> {
    let at = native_timestamp(&value["timestamp"]);
    list(&value["message"]["content"])
        .iter()
        .filter_map(|b| {
            let (kind, call) = match text(&b["type"]) {
                "tool_use" => ("tool.invocation", &b["id"]),
                "tool_result" => ("tool.result", &b["tool_use_id"]),
                "text" if value["type"] == "assistant" => ("provider.response", &b["tool_use_id"]),
                _ => return None,
            };
            Some(frame(kind, call, &Value::Null, &at))
        })
        .collect()
}

pub fn codex_activity(value: &Value) -> Vec<Value> {
    let p = &value["payload"];
    if value["type"] != "response_item" || !p.is_object() {
        return vec![];
    }
    let kind = match text(&p["type"]) {
        "reasoning" => return vec![],
        "message" if p["role"] != "assistant" => return vec![],
        "function_call" | "custom_tool_call" => "tool.invocation",
        "function_call_output" | "custom_tool_call_output" => "tool.result",
        "message" => "provider.response",
        _ => return vec![gap("unknown-frame")],
    };
    vec![frame(
        kind,
        &p["call_id"],
        &p["turn_id"],
        &native_timestamp(&value["timestamp"]),
    )]
}

pub struct Collector<'a> {
    pub provider: &'a str,
    pub source_id: &'a str,
    pub attribution: &'a Value,
    pub recorder: &'a mut dyn AgentActivityPort,
    pub clock: &'a Sources,
}

impl Collector<'_> {
    pub fn collect_native_activity(
        &mut self,
        offset: u64,
        line: &str,
        mut parse: impl FnMut(&Value) -> Vec<Value>,
    ) -> Result<usize> {
        check(line.len() <= FRAME, "ACTIVITY_SOURCE_FRAME_LIMIT")?;
        let frames = match jsjson::document(line) {
            Ok(raw) => parse(&raw),
            Err(_) => vec![gap("unknown-frame")],
        };
        if frames.is_empty() {
            return Ok(0);
        }
        // This is the original UTF-8 line (before jsjson sentinel encoding).
        let hash = hex::encode(Sha256::digest(line.as_bytes()));
        let source = self.source_id;
        for (i, f) in frames.iter().enumerate() {
            let conflict = f["providerTurnId"].is_string()
                && self.attribution["providerTurnId"].is_string()
                && f["providerTurnId"] != self.attribution["providerTurnId"];
            let kind = text(&f["kind"]);
            let call = text(&f["toolCallId"]);
            let invocation = || activity_identity(&format!("{source}:tool:{call}"));
            let id = if kind == "tool.invocation" && !call.is_empty() {
                invocation()
            } else {
                self.clock.id()
            };
            let mut row = json!({"schemaVersion":1,"eventId":id,"sourceKey":format!("{source}:{offset}:{i}:{hash}")});
            merge(&mut row, self.attribution);
            row["provider"] = self.provider.into();
            if kind == "tool.result" && !call.is_empty() && !conflict {
                row["parentEventId"] = invocation().into();
            }
            if !conflict && f.get("startedAt").is_some() {
                row["startedAt"] = f["startedAt"].clone();
            }
            row["observedAt"] = self.clock.now().into();
            if f.get("occurredAt").is_some() {
                row["occurredAt"] = f["occurredAt"].clone();
            }
            let partial = conflict || kind == "capture.gap";
            let operation = if kind == "provider.response" {
                "agent"
            } else if partial {
                "capture"
            } else {
                "tool"
            };
            merge(
                &mut row,
                &json!({"kind":if conflict {"capture.gap"} else {kind},"provenance":"provider-native",
                "coverage":if partial {"partial"} else {"complete-for-source"},"operation":operation,"outcome":"observed",
                "payloadRef":format!("{source}#byte={offset}"),"sourceHash":hash}),
            );
            if conflict {
                row["gap"] = "attribution-conflict".into();
            } else {
                for key in ["toolCallId", "usage", "gap"] {
                    if let Some(v) = f.get(key) {
                        row[key] = v.clone();
                    }
                }
            }
            self.recorder.append(row)?;
        }
        Ok(frames.len())
    }
}
