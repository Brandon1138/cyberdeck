use super::{conversation_preview, space, wire::trim};
use crate::jsjson;
use serde_json::{Value, json};

#[derive(Default)]
pub struct CodexScreenProgress {
    previous: String,
    revision: u64,
}

fn busy(line: &str) -> bool {
    let line = line.trim_start_matches(|c: char| !c.is_alphanumeric());
    let Some(verb) = line.get(..7) else {
        return false;
    };
    verb.eq_ignore_ascii_case("working")
        && line[7..]
            .trim_start_matches(space)
            .strip_prefix('(')
            .is_some_and(|s| s.to_ascii_lowercase().contains("esc to interrupt"))
}
impl CodexScreenProgress {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn observe(&mut self, frame: &str) -> u64 {
        // Only a changed body above the *last* busy footer is progress.
        let mut end = frame.len();
        for row in frame.rsplit('\n') {
            end -= row.len();
            if busy(row) {
                let body = frame[..end]
                    .split('\n')
                    .map(|s| s.trim_end_matches(space))
                    .collect::<Vec<_>>()
                    .join("\n");
                let body = trim(&body);
                if !body.is_empty() && body != self.previous {
                    self.previous.clear();
                    self.previous.push_str(body);
                    self.revision += 1;
                }
                break;
            }
            end = end.saturating_sub(1);
        }
        self.revision
    }
}

pub fn codex_starting(frame: &str) -> bool {
    frame.split(['\n', '\r', '\u{2028}', '\u{2029}']).any(|s| {
        let Some(s) = trim(s)
            .strip_prefix('•')
            .filter(|s| s.starts_with(space))
            .and_then(|s| trim(s).strip_prefix("Starting MCP servers ("))
        else {
            return false;
        };
        let Some((a, b)) = s
            .split_once('/')
            .and_then(|(a, rest)| rest.split_once("):").map(|(b, _)| (a, b)))
        else {
            return false;
        };
        [a, b]
            .iter()
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

pub struct BoundedReplayTail {
    pub text: String,
    pub truncated: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderWorkCycle {
    pub id: u64,
    pub active: bool,
}

// Input frame is empty on an unreliable projection. Historical text can
// preserve a draft hold but must never authorize input.
pub trait ReplayDigest {
    fn new(replay_chars: usize) -> Self;
    fn append_bytes(&mut self, bytes: &[u8]);
    fn reset(&mut self, replay: &str);
    fn frame_text(&self) -> std::borrow::Cow<'_, str>;
    fn input_frame_text(&self) -> &str;
    fn current_screen(&self) -> Option<&str>;
    fn stripped_tail(&self, max_chars: usize) -> BoundedReplayTail;
    fn token_count(&self) -> Option<u64>;
    fn version(&self) -> u64;
    fn codex_work_cycle(&self) -> Option<ProviderWorkCycle>;
    fn marker_terminal_activity(&self, provider: &str) -> &'static str;
    fn frame_composer_state(provider: &str, frame: &str, modal_open: bool) -> Value;
    fn frame_input_ready(provider: &str, frame: &str) -> bool;
    fn detect_provider_limit(tail: &BoundedReplayTail) -> Option<Value>;
    fn detect_session_fault(tail: &BoundedReplayTail) -> Option<Value>;
    fn frame_fallback_result(frame: &str) -> String;
    fn terminal_fallback_result(replay: &str) -> String;
}

pub struct ReplayObservation<D> {
    digest: D,
    progress: CodexScreenProgress,
}
impl<D: ReplayDigest> ReplayObservation<D> {
    pub fn append_bytes(&mut self, bytes: &[u8]) {
        self.digest.append_bytes(bytes);
    }
    pub fn reset(&mut self, replay: &str) {
        self.digest.reset(replay);
        self.progress.reset();
    }
    pub fn frame_text(&self) -> std::borrow::Cow<'_, str> {
        self.digest.frame_text()
    }
    pub fn modal_frame_text(&self) -> &str {
        self.digest.input_frame_text()
    }
    pub fn stripped_tail(&self, max_chars: usize) -> BoundedReplayTail {
        self.digest.stripped_tail(max_chars)
    }
    pub fn token_count(&self) -> Option<u64> {
        self.digest.token_count()
    }
    pub fn version(&self) -> u64 {
        self.digest.version()
    }
    pub fn progress_version(&mut self, provider: &str) -> u64 {
        if provider == "codex" {
            self.progress.observe(self.digest.input_frame_text())
        } else {
            0
        }
    }
    pub fn work_cycle(&self, provider: &str) -> Option<ProviderWorkCycle> {
        (provider == "codex")
            .then(|| self.digest.codex_work_cycle())
            .flatten()
    }
}

pub struct WorkerTurnObservationAdapter<D>(std::marker::PhantomData<D>);
impl<D: ReplayDigest> WorkerTurnObservationAdapter<D> {
    pub fn create_replay(replay_chars: usize) -> ReplayObservation<D> {
        ReplayObservation {
            digest: D::new(replay_chars),
            progress: CodexScreenProgress::default(),
        }
    }
    pub fn activity(provider: &str, replay: &ReplayObservation<D>) -> &'static str {
        replay.digest.marker_terminal_activity(provider)
    }
    pub fn starting(provider: &str, replay: &ReplayObservation<D>) -> bool {
        provider == "codex" && codex_starting(replay.modal_frame_text())
    }
    pub fn composer(provider: &str, replay: &ReplayObservation<D>) -> Value {
        let d = &replay.digest;
        let frame = d
            .current_screen()
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or_else(|| replay.frame_text());
        let activity = Self::activity(provider, replay);
        let mut state = D::frame_composer_state(provider, &frame, activity == "needs-input");
        state["inputReady"] = Value::Bool(
            state["modalOpen"] == false
                && state["occupied"] == false
                && (provider != "cursor" || activity != "working")
                && D::frame_input_ready(
                    provider,
                    if provider == "grok" {
                        &frame
                    } else {
                        d.input_frame_text()
                    },
                ),
        );
        state
    }
    pub fn fatal_termination(tail: &BoundedReplayTail, at: &str) -> Option<Value> {
        let fault = if let Some(limit) = D::detect_provider_limit(tail) {
            limit
        } else {
            let mut fault = D::detect_session_fault(tail)?;
            fault["kind"] = "provider-fault".into();
            fault
        };
        Some(
            json!({"kind":fault["kind"],"reason":fault["reason"],"detail":fault["detail"],"at":at}),
        )
    }
    pub fn compact_frame(frame: &str, max: Option<usize>) -> String {
        truncate_result(&D::frame_fallback_result(frame), max.unwrap_or(1200))
    }
    pub fn compact_terminal(replay: &str, max: Option<usize>) -> String {
        truncate_result(&Self::fallback_terminal(replay), max.unwrap_or(1200))
    }
    pub fn fallback_terminal(replay: &str) -> String {
        D::terminal_fallback_result(replay)
    }
    pub fn truncate_result(text: &str, max: usize) -> String {
        truncate_result(text, max)
    }
    pub fn preview(input: &Value) -> Value {
        conversation_preview(input)
    }
}

pub fn truncate_result(text: &str, max: usize) -> String {
    let bounded = max.clamp(200, 4000);
    let len = jsjson::utf16_len(text);
    if len <= bounded {
        return text.into();
    }
    let marker = format!("\n\n[elided; original length: {len} characters]");
    jsjson::utf16_slice(text, 0, Some((bounded - marker.len()) as isize)) + &marker
}
