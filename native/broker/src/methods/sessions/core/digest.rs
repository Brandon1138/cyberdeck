//! Use the live digest directly. No second replay buffer or screen parser.
use crate::runtime::{observe, terminal as t};
use serde_json::{Value, json};
use std::borrow::Cow;

impl observe::ReplayDigest for t::ReplayDigest {
    fn new(capacity: usize) -> Self {
        Self::new(capacity)
    }
    fn append_bytes(&mut self, chunk: &[u8]) {
        self.append_bytes(chunk)
    }
    fn reset(&mut self, s: &str) {
        self.reset(s)
    }
    fn frame_text(&self) -> Cow<'_, str> {
        self.frame_text()
    }
    fn input_frame_text(&self) -> &str {
        self.input_frame_text()
    }
    fn current_screen(&self) -> Option<&str> {
        self.current_screen().map(|s| s.text.as_str())
    }
    fn stripped_tail(&self, n: usize) -> observe::BoundedReplayTail {
        let tail = self.stripped_tail(n);
        observe::BoundedReplayTail {
            text: tail.text.into_owned(),
            truncated: tail.truncated,
        }
    }
    fn token_count(&self) -> Option<u64> {
        self.token_count()
    }
    fn version(&self) -> u64 {
        self.version()
    }
    fn codex_work_cycle(&self) -> Option<observe::ProviderWorkCycle> {
        self.codex_work_cycle().map(|c| observe::ProviderWorkCycle {
            id: c.id,
            active: c.active,
        })
    }
    fn marker_terminal_activity(&self, provider: &str) -> &'static str {
        use t::ProviderTerminalActivity::*;
        match self.activity(provider) {
            Working => "working",
            AwaitingInput => "awaiting-input",
            NeedsInput => "needs-input",
            Unknown => "unknown",
        }
    }
    fn frame_composer_state(provider: &str, frame: &str, modal: bool) -> Value {
        json!(t::frame_composer_state(provider, frame, modal))
    }
    fn frame_input_ready(provider: &str, frame: &str) -> bool {
        t::frame_input_ready(provider, frame)
    }
    fn detect_provider_limit(tail: &observe::BoundedReplayTail) -> Option<Value> {
        t::detect_provider_limit_termination_in_tail(&borrow(tail)).map(|v| json!(v))
    }
    fn detect_session_fault(tail: &observe::BoundedReplayTail) -> Option<Value> {
        t::detect_session_fatal_error_in_tail(&borrow(tail)).map(|v| json!(v))
    }
    fn frame_fallback_result(frame: &str) -> String {
        t::frame_fallback_result(frame)
    }
    fn terminal_fallback_result(replay: &str) -> String {
        t::terminal_fallback_result(replay)
    }
}
fn borrow(tail: &observe::BoundedReplayTail) -> t::BoundedReplayTail<'_> {
    t::BoundedReplayTail {
        text: Cow::Borrowed(&tail.text),
        truncated: tail.truncated,
    }
}
