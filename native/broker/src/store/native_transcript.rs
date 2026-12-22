//! Incremental projection of an explicitly resolved native transcript.
//! Bindings and provider discovery belong to the caller. Never follow a
//! path from a copied catalog or search the operator's home automatically.
use super::{
    JsonlOffsetReader, Result, StoreError, list, native_telemetry, string, transcript_lines::*,
    wire,
};
use super::{native_turns::PendingTurns, seen_ids::SeenIds};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct BoundSource {
    pub path: PathBuf,
    pub provider: String,
    pub session_id: String,
    pub native_session_id: String,
    pub cwd: String,
}
pub struct NativeTranscriptReader {
    source: BoundSource,
    reader: JsonlOffsetReader,
    state: Projection,
    observations: Observations,
    observation_reader: JsonlOffsetReader,
    closed: Option<String>,
}
#[derive(Default)]
struct Observations {
    opening: ClaudeOpening,
    model: Option<Value>,
    weekly: Value,
    session: Value,
}
#[derive(Default)]
struct Projection {
    opening: ClaudeOpening,
    messages: VecDeque<Value>,
    turns: PendingTurns,
    codex_ids: SeenIds,
    activity: Value,
    stops: ClaudeTurnStops,
    closed_offset: Option<u64>,
}

impl NativeTranscriptReader {
    pub fn new(source: BoundSource) -> Self {
        Self {
            source,
            reader: JsonlOffsetReader::default(),
            state: Projection::default(),
            observations: Observations::default(),
            observation_reader: JsonlOffsetReader::default(),
            closed: None,
        }
    }
    pub fn offset(&self) -> u64 {
        self.reader.offset()
    }
    pub fn session_id(&self) -> &str {
        &self.source.session_id
    }

    /// Refresh using the latest durable ledger. A Codex receipt only closes
    /// history through its exact source frame, regardless of timestamp ties.
    pub fn refresh(&mut self, ledger: &Value, now: &str) -> Result<()> {
        self.refresh_with_history(ledger, now, |_| false)
    }

    pub(super) fn refresh_with_history(
        &mut self,
        ledger: &Value,
        now: &str,
        remembered: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let result = self
            .refresh_observations(now)
            .and_then(|()| self.scan(ledger, now, remembered));
        if let Err(error) = &result {
            self.reset_turns();
            // The independently attributed observations survive strict parser
            // failures. Never retain them across a change of authority.
            if matches!(
                error.code(),
                "NATIVE_BINDING_CONFLICT" | "NATIVE_CONVERSATION_CLEARED"
            ) {
                self.reset_observations();
            }
        }
        result
    }

    fn reset_turns(&mut self) {
        self.reader = JsonlOffsetReader::default();
        self.state = Projection::default();
        self.closed = None;
    }

    fn reset_observations(&mut self) {
        self.observation_reader = JsonlOffsetReader::default();
        self.observations = Observations::default();
    }

    /// Fleet may read model and budget without validating turns or previews.
    /// Both observations tolerate malformed lines and ignore torn suffixes.
    pub fn refresh_observations(&mut self, now: &str) -> Result<()> {
        let result = self.scan_observations(now);
        if result.is_err() {
            self.reset_observations();
            self.reset_turns();
        }
        result
    }

    fn scan_observations(&mut self, now: &str) -> Result<()> {
        let source = &self.source;
        let codex = source.provider == "codex";
        if !codex && source.provider != "claude" {
            return Err(StoreError::Invalid("NATIVE_CONVERSATION_UNBOUND"));
        }
        if !source.path.try_exists()? {
            return Err(StoreError::Invalid("NATIVE_SOURCE_MISSING"));
        }
        if codex {
            let meta = read_codex_metadata(&source.path)?
                .ok_or(StoreError::Invalid("NATIVE_BINDING_CONFLICT"))?;
            if meta["id"] != source.native_session_id || meta["cwd"] != source.cwd {
                return Err(StoreError::Invalid("NATIVE_BINDING_CONFLICT"));
            }
        }
        self.observation_reader.scan(
            &source.path,
            &mut self.observations,
            |s| *s = Observations::default(),
            |state, line, _, _| {
                let Ok(frame) = crate::jsjson::document(line) else {
                    return Ok(());
                };
                check_frame(source, &frame, &mut state.opening)?;
                if let Some(model) = native_telemetry::model(&frame, codex) {
                    state.model = Some(model);
                }
                if codex {
                    native_telemetry::observe(&frame, now, &mut state.weekly, &mut state.session);
                }
                Ok(())
            },
        )
    }

    fn scan(&mut self, ledger: &Value, now: &str, remembered: impl Fn(&str) -> bool) -> Result<()> {
        let source = &self.source;
        let codex = source.provider == "codex";
        let receipts = || {
            list(ledger, "turns")
                .iter()
                .chain(ledger.get("lastNativeTurn"))
        };
        let seen: HashSet<_> = receipts()
            .filter_map(|t| t["data"]["semanticTurnId"].as_str())
            .collect();
        let closed = receipts()
            .rev()
            .filter(|t| t["data"]["transport"] == "provider-native")
            .find_map(|t| t["data"]["semanticTurnId"].as_str()?.strip_prefix("codex:"));
        if codex && closed != self.closed.as_deref() {
            self.closed = closed.map(str::to_owned);
            // Re-find the boundary even when the previous scan had evicted this turn.
            self.reader = JsonlOffsetReader::default();
        }
        let unseen = |id: &str, at: &str| {
            let key = format!("{}:{id}", source.provider);
            !seen.contains(key.as_str())
                && !remembered(&key)
                && (codex || Some(at) > ledger["providerOccurredThrough"].as_str())
        };
        self.state.turns.retain(unseen)?;
        self.reader.scan(
            &source.path,
            &mut self.state,
            |s| *s = Projection::default(),
            |state, line, offset, len| {
                if wire::trim(line).is_empty() {
                    return Ok(());
                }
                let frame = crate::jsjson::document(line)
                    .map_err(|_| StoreError::Invalid("NATIVE_FRAME_INVALID"))?;
                let payload = &frame["payload"];
                check_frame(source, &frame, &mut state.opening)?;
                let turns = if codex {
                    let turn = parse_codex_turn(line, now)
                        .or_else(|| parse_codex_abort(line, offset, now));
                    if frame["type"] == "event_msg"
                        && payload["type"] == "task_complete"
                        && turn.is_none()
                    {
                        return Err(StoreError::Invalid("NATIVE_FINAL_INVALID"));
                    }
                    turn.into_iter().collect::<Vec<_>>()
                } else {
                    state.stops.observe(line, now)
                };
                if let Some(m) = message(&frame, codex) {
                    if state.messages.len() == 40 {
                        state.messages.pop_front();
                    }
                    state.messages.push_back(m);
                }
                if let Some(next) = parse_native_activity(&source.provider, line, offset, &turns) {
                    state.observe_activity(next);
                }
                for turn in turns {
                    let id = string(&turn, "id")?;
                    if codex && !state.codex_ids.insert(id)? {
                        continue;
                    }
                    if codex && Some(id) == closed && state.closed_offset.is_none() {
                        state.closed_offset = Some(offset + len as u64);
                        continue;
                    }
                    if (!codex || closed.is_none() || state.closed_offset.is_some())
                        && unseen(id, string(&turn, "occurredAt")?)
                    {
                        state.turns.push(turn)?;
                    }
                }
                Ok(())
            },
        )
    }

    pub fn read_transcript_messages(&self) -> Vec<Value> {
        self.state.messages.iter().cloned().collect()
    }
    pub fn read_observed_model(&self) -> Option<Value> {
        self.observations.model.clone()
    }
    pub fn read_provider_budget_telemetry(&self, weekly: bool) -> Value {
        let result = if weekly {
            &self.observations.weekly
        } else {
            &self.observations.session
        };
        if result.is_null() {
            json!({})
        } else {
            result.clone()
        }
    }
    pub fn observe_provider_turns(&self) -> Result<Value> {
        let source = &self.source;
        let mut turns = self.state.turns.collect()?;
        if source.provider == "claude" {
            turns.sort_by(|a, b| {
                a["occurredAt"]
                    .as_str()
                    .cmp(&b["occurredAt"].as_str())
                    .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
            });
        }
        for turn in &mut turns {
            let mut projected = json!({
                "providerTurnId": turn["id"],
                "providerOccurredAt": turn["occurredAt"],
                "text": null,
                "transport": "provider-native"
            });
            projected["text"] = turn["text"].take();
            projected["data"] = turn["data"].take();
            projected["data"]["nativeSessionId"] = source.native_session_id.clone().into();
            *turn = projected;
        }
        let activity = self.state.activity["state"].as_str().unwrap_or("unknown");
        let mut result = json!({"turns": [], "activity": activity});
        result["turns"] = Value::Array(turns);
        if let Some(e) = self.state.activity.get("evidence") {
            let mut evidence = e.clone();
            evidence["nativeSessionId"] = source.native_session_id.clone().into();
            evidence["receiptData"] = json!({"nativeSessionId":source.native_session_id});
            result["evidence"] = evidence;
        }
        Ok(result)
    }
}

impl Projection {
    fn observe_activity(&mut self, next: Value) {
        let prior = &self.activity["evidence"];
        let evidence = &next["evidence"];
        if let (Some(a), Some(b)) = (
            evidence["occurredAt"].as_str(),
            prior["occurredAt"].as_str(),
        ) && a < b
        {
            return;
        }
        if next["state"] == "idle"
            && self.activity["state"] == "working"
            && prior["providerTurnId"].is_string()
            && evidence["providerTurnId"].is_string()
            && prior["providerTurnId"] != evidence["providerTurnId"]
        {
            return;
        }
        self.activity = next;
    }
}

// Claude also writes the local /clear command into the NEW conversation.
// Only its opening, linked to the bound predecessor, can be a replay.
#[derive(Default)]
enum ClaudeOpening {
    #[default]
    Header,
    Derived,
    Caveat(String),
    Closed,
}

impl ClaudeOpening {
    fn observe(&mut self, source: &BoundSource, frame: &Value) -> Result<()> {
        let local = frame["sessionId"] == source.native_session_id && frame["cwd"] == source.cwd;
        if super::observation::is_claude_clear_frame(frame) {
            if !matches!(self, Self::Caveat(id) if local && frame["rowSource"] == "local"
                && frame["parentUuid"].as_str() == Some(id.as_str()))
            {
                return Err(StoreError::Invalid("NATIVE_CONVERSATION_CLEARED"));
            }
            *self = Self::Closed;
            return Ok(());
        }
        match frame["type"].as_str() {
            Some("derived-from") => {
                let prior = &frame["sessions"][0];
                *self = if matches!(self, Self::Header)
                    && source.native_session_id != source.session_id
                    && frame["sessionId"] == source.native_session_id
                    && prior["type"] == "claude_code_session"
                    && prior["via"] == "clear"
                    && prior["id"] == source.session_id
                {
                    Self::Derived
                } else {
                    Self::Closed
                };
            }
            Some("user")
                if matches!(self, Self::Derived)
                    && local
                    && frame["isMeta"] == true
                    && frame["rowSource"] == "harness"
                    && frame.get("parentUuid") == Some(&Value::Null)
                    && frame["message"]["content"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("<local-command-caveat>")) =>
            {
                *self = frame["uuid"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map_or(Self::Closed, |id| Self::Caveat(id.into()));
            }
            Some("user" | "assistant" | "system") => *self = Self::Closed,
            _ => {}
        }
        Ok(())
    }
}

fn check_frame(source: &BoundSource, frame: &Value, opening: &mut ClaudeOpening) -> Result<()> {
    let payload = &frame["payload"];
    if source.provider == "codex"
        && frame["type"] == "session_meta"
        && (payload["id"] != source.native_session_id
            || payload["cwd"] != source.cwd
            || payload["originator"] != "codex-tui"
            || payload["source"].get("subagent").is_some())
    {
        return Err(StoreError::Invalid("NATIVE_BINDING_CONFLICT"));
    }
    if source.provider == "claude" {
        opening.observe(source, frame)?;
    }
    Ok(())
}

fn message(frame: &Value, codex: bool) -> Option<Value> {
    let block = if codex {
        &frame["payload"]
    } else {
        &frame["message"]
    };
    let (role, text) = if codex && frame["type"] == "event_msg" {
        match block["type"].as_str()? {
            "task_complete" => (
                "assistant",
                block["last_agent_message"].as_str()?.to_owned(),
            ),
            "agent_message" => ("assistant", block["message"].as_str()?.to_owned()),
            "user_message" => ("user", block["message"].as_str()?.to_owned()),
            _ => return None,
        }
    } else {
        if codex {
            if frame["type"] != "response_item" || block["type"] != "message" {
                return None;
            }
        } else if frame["isSidechain"] == true
            || frame["isMeta"] == true
            || !matches!(frame["type"].as_str(), Some("assistant" | "user"))
        {
            return None;
        }
        let role = block["role"].as_str()?;
        if !matches!(role, "assistant" | "user") {
            return None;
        }
        let text = block["content"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| {
                list(block, "content")
                    .iter()
                    .filter(|item| {
                        if codex {
                            matches!(item["type"].as_str(), Some("input_text" | "output_text"))
                        } else {
                            item["type"] == "text"
                        }
                    })
                    .filter_map(|item| item["text"].as_str())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            });
        (role, text)
    };
    let text = wire::trim(&text);
    if text.is_empty()
        || role == "user"
            && [
                "<command-",
                "<local-command",
                "<bash-",
                "<system-reminder",
                "<environment_context",
                "<user_instructions",
            ]
            .iter()
            .any(|prefix| text.starts_with(prefix))
    {
        return None;
    }
    let mut result = json!({"role":role,"text":text});
    if frame["timestamp"].is_string() {
        result["occurredAt"] = frame["timestamp"].clone();
    }
    Some(result)
}
