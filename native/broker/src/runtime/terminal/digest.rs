use super::{
    control::{self, Escape},
    *,
};
use std::borrow::Cow;

pub const ACTIVITY_MARKERS: [&str; 12] = [
    "esc to interrupt",
    "Composing",
    "Working",
    "Cursor is waiting for you",
    "Add a follow-up",
    "Write tests for",
    "? for shortcuts",
    "> Plan mode:",
    "ctrl+c to stop",
    "No matches",
    "/run-everything",
    "/model [filter]",
];
pub const BLOCKED_PROMPT_TAIL_CHARS: usize = 8000;
pub const TOKEN_COUNT_MAX_SPAN: usize = 32;
const OVERLAP: usize = 64;

/// Borrow the suffix except when the TS slice severs a surrogate pair.
pub(super) fn suffix(s: &str, mut n: usize) -> Cow<'_, str> {
    if n == 0 {
        return Cow::Borrowed("");
    }
    if s.contains('\u{fdd0}') && n < s.len() {
        return Cow::Owned(crate::jsjson::utf16_slice(s, -(n as isize), None));
    }
    if n >= s.len() {
        return Cow::Borrowed(s);
    }
    let start = s.len() - n;
    if s.as_bytes()[start..].is_ascii() {
        return Cow::Borrowed(&s[start..]);
    }
    for (i, c) in s.char_indices().rev() {
        if n == 0 {
            return Cow::Borrowed(&s[i + c.len_utf8()..]);
        }
        if n < c.len_utf16() {
            return Cow::Owned(crate::jsjson::from_utf16(s[i..].encode_utf16().skip(1)));
        }
        n -= c.len_utf16();
    }
    Cow::Borrowed(s)
}

#[derive(Default)]
struct Tail {
    text: String,
    len: usize,
    offset: usize,
}
impl Tail {
    fn push(&mut self, s: &str) {
        self.len += units(s);
        self.text.push_str(s);
        if self.len > 2 * ReplayDigest::TAIL_CHARS {
            self.offset += self.len - ReplayDigest::TAIL_CHARS;
            self.len = ReplayDigest::TAIL_CHARS;
            self.text = suffix(&self.text, self.len).into_owned();
        }
    }
    fn end(&self) -> usize {
        self.offset + self.len
    }
    fn last(&self, n: usize) -> Cow<'_, str> {
        if self.len <= n {
            Cow::Borrowed(&self.text)
        } else {
            suffix(&self.text, n)
        }
    }
}
fn update_markers(search: &str, base: usize, markers: &mut [i64; 12]) {
    for (i, m) in ACTIVITY_MARKERS.iter().enumerate() {
        if let Some(at) = search.rfind(m) {
            markers[i] = (base + crate::jsjson::utf16_len(&search[..at])) as i64
        }
    }
}
pub(super) fn osc_evidence(segment: &str, raw_start: usize, mut visit: impl FnMut(&str, i64)) {
    let mut at = 0;
    let mut offset = raw_start;
    while let Some(i) = segment[at..].find("\x1b]") {
        offset += units(&segment[at..at + i]);
        at += i;
        let (token, n) = control::escape(&segment[at..]);
        if let Escape::Osc(body) = token {
            visit(body, offset as i64)
        }
        offset += units(&segment[at..at + n]);
        at += n;
    }
}
pub(super) const WAIT: &str = "777;notify;Cursor;Cursor is waiting for you";

pub struct ReplayDigest {
    replay_chars: usize,
    decoder: Vec<u8>,
    screen: InputScreen,
    markers: [i64; 12],
    raw_markers: [i64; 12],
    raw_seam: String,
    raw_offset: usize,
    carry: String,
    stripped: Tail,
    normalized: Tail,
    frame_offset: usize,
    braille: i64,
    title: Option<String>,
    title_at: i64,
    waiting_at: i64,
    tokens: Option<u64>,
    version: u64,
    cycle: Option<ProviderWorkCycle>,
    discarding_osc: bool,
    osc_escape: bool,
}
impl Default for ReplayDigest {
    fn default() -> Self {
        Self::new(Self::DEFAULT_REPLAY_CHARS)
    }
}
impl ReplayDigest {
    pub const DEFAULT_REPLAY_CHARS: usize = 128 * 1024;
    pub const TAIL_CHARS: usize = 32_000;
    pub const MAX_CARRY_CHARS: usize = 8192;
    pub const FRAME_CHARS: usize = 16_000;
    pub fn new(replay_chars: usize) -> Self {
        Self {
            replay_chars: replay_chars.max(1),
            decoder: vec![],
            screen: InputScreen::new(),
            markers: [-1; 12],
            raw_markers: [-1; 12],
            raw_seam: String::new(),
            raw_offset: 0,
            carry: String::new(),
            stripped: Tail::default(),
            normalized: Tail::default(),
            frame_offset: 0,
            braille: -1,
            title: None,
            title_at: -1,
            waiting_at: -1,
            tokens: None,
            version: 0,
            cycle: None,
            discarding_osc: false,
            osc_escape: false,
        }
    }
    pub fn version(&self) -> u64 {
        self.version
    }
    pub fn reset(&mut self, replay: &str) {
        let version = self.version;
        *self = Self::new(self.replay_chars);
        self.version = version;
        self.append(replay)
    }
    pub fn append_bytes(&mut self, chunk: &[u8]) {
        if self.decoder.is_empty()
            && let Ok(text) = std::str::from_utf8(chunk)
        {
            self.append(text);
            return;
        }
        let mut bytes = std::mem::take(&mut self.decoder);
        bytes.extend_from_slice(chunk);
        let mut rest = &bytes[..];
        let mut text = String::new();
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    text.push_str(s);
                    break;
                }
                Err(e) => {
                    text.push_str(
                        std::str::from_utf8(&rest[..e.valid_up_to()]).expect("valid prefix"),
                    );
                    rest = &rest[e.valid_up_to()..];
                    if let Some(skip) = e.error_len() {
                        text.push('�');
                        rest = &rest[skip..];
                    } else {
                        self.decoder.extend_from_slice(rest);
                        break;
                    }
                }
            }
        }
        self.append(&text);
    }
    pub fn append(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.version += 1;
        let base = self.raw_offset.saturating_sub(OVERLAP);
        self.raw_seam.push_str(chunk);
        update_markers(&self.raw_seam, base, &mut self.raw_markers);
        self.raw_offset += units(chunk);
        self.raw_seam = suffix(&self.raw_seam, OVERLAP).into_owned();
        let mut text = chunk;
        if self.discarding_osc {
            let end = if self.osc_escape && chunk.starts_with('\\') {
                Some(1)
            } else {
                control::osc_end(chunk)
            };
            self.osc_escape = chunk.ends_with('\x1b');
            let Some(end) = end else { return };
            self.discarding_osc = false;
            self.osc_escape = false;
            text = &chunk[end..];
        }
        let mut joined = std::mem::take(&mut self.carry);
        let pending = if joined.is_empty() {
            text
        } else {
            joined.push_str(text);
            &joined
        };
        let (mut cut, osc) = control::cut(pending);
        if units(&pending[cut..]) <= Self::MAX_CARRY_CHARS {
            self.carry.push_str(&pending[cut..]);
        } else if osc {
            self.discarding_osc = true;
            self.osc_escape = pending.ends_with('\x1b');
        } else {
            cut = pending.len()
        }
        if cut == 0 {
            return;
        }
        let start = self.raw_offset - units(pending);
        let segment = &pending[..cut];
        osc_evidence(segment, start, |body, pos| {
            if let Some(title) = body.strip_prefix("0;")
                && !title.contains('\x1b')
            {
                self.title = Some(title.to_owned());
                self.title_at = pos;
            }
            match body {
                WAIT => self.waiting_at = pos,
                "7501;state=working:app=codex" if !self.cycle.is_some_and(|c| c.active) => {
                    self.cycle = Some(ProviderWorkCycle {
                        id: self.cycle.map_or(1, |c| c.id + 1),
                        active: true,
                    })
                }
                "7501;state=done:app=codex" | "7501;state=idle:app=codex" => {
                    if let Some(c) = &mut self.cycle {
                        c.active = false
                    }
                }
                _ => {}
            }
        });
        if let Some(i) = segment.rfind("\x1b[2J") {
            self.ingest(&segment[..i], start);
            self.frame_offset = self.normalized.end();
            self.ingest(&segment[i..], start + units(&segment[..i]));
        } else {
            self.ingest(segment, start)
        }
    }
    fn ingest(&mut self, s: &str, at: usize) {
        if s.is_empty() {
            return;
        }
        self.screen.append_at(s, at);
        let stripped = strip_terminal_control(s);
        let normalized = plain_terminal_text(s);
        let mut search = self.stripped.last(OVERLAP).into_owned();
        let base = self.stripped.end().saturating_sub(OVERLAP);
        search.push_str(&stripped);
        update_markers(&search, base, &mut self.markers);
        if let Some(i) = search.rfind(braille) {
            self.braille = (base + crate::jsjson::utf16_len(&search[..i])) as i64
        }
        let mut tokens = self.normalized.last(TOKEN_COUNT_MAX_SPAN).into_owned();
        tokens.push_str(&normalized);
        self.tokens = plain_token_count(&tokens).or(self.tokens);
        self.stripped.push(&stripped);
        self.normalized.push(&normalized);
    }
    pub fn stripped_tail(&self, n: usize) -> BoundedReplayTail<'_> {
        BoundedReplayTail {
            text: self.stripped.last(n),
            truncated: self.stripped.offset > 0 || self.stripped.len > n,
        }
    }
    pub fn frame_text(&self) -> Cow<'_, str> {
        self.normalized
            .last(Self::FRAME_CHARS.min(self.normalized.end() - self.frame_offset))
    }
    pub fn current_screen(&self) -> Option<&RenderedTerminalScreen> {
        self.screen.snapshot()
    }
    pub(crate) fn input_projection_gap(&self) -> Option<&'static str> {
        if !self.decoder.is_empty() || self.carry.starts_with('\x1b') || self.discarding_osc {
            return Some("The terminal output ends in a partial character or control sequence.");
        }
        self.screen.projection_gap()
    }
    pub fn input_frame_text(&self) -> &str {
        self.screen.text()
    }
    pub fn codex_work_cycle(&self) -> Option<ProviderWorkCycle> {
        self.cycle
    }
    pub fn token_count(&self) -> Option<u64> {
        self.tokens
    }
    pub fn last_index_of(&self, marker: &str) -> i64 {
        ACTIVITY_MARKERS
            .iter()
            .position(|m| *m == marker)
            .map_or(-1, |i| self.markers[i])
    }
    pub fn last_raw_index_of(&self, marker: &str) -> i64 {
        ACTIVITY_MARKERS
            .iter()
            .position(|m| *m == marker)
            .map_or(-1, |i| self.raw_markers[i])
    }
    pub fn last_braille_index(&self) -> i64 {
        self.braille
    }
    pub fn title_position(&self) -> i64 {
        if self.raw_offset as i64 - self.title_at > self.replay_chars as i64 {
            -1
        } else {
            self.title_at
        }
    }
    pub fn last_title(&self) -> Option<&str> {
        self.title.as_deref().filter(|_| self.title_position() >= 0)
    }
    pub fn waiting_notification_position(&self) -> i64 {
        if self.raw_offset as i64 - self.waiting_at > self.replay_chars as i64 {
            -1
        } else {
            self.waiting_at
        }
    }
    pub fn blocked_prompt_index(&self, provider: &str) -> i64 {
        let text = self.stripped.last(BLOCKED_PROMPT_TAIL_CHARS);
        let index = blocked_prompt_index_in_tail(provider, &text);
        if index < 0 {
            -1
        } else {
            index
                + self
                    .stripped
                    .end()
                    .saturating_sub(BLOCKED_PROMPT_TAIL_CHARS) as i64
        }
    }
    pub fn activity(&self, provider: &str) -> ProviderTerminalActivity {
        marker_terminal_activity(provider, self)
    }
    pub fn composer(
        &self,
        provider: &str,
        activity: ProviderTerminalActivity,
    ) -> ComposerObservation {
        let mut c = match self.current_screen() {
            Some(screen) => frame_composer_state(
                provider,
                &screen.text,
                activity == ProviderTerminalActivity::NeedsInput,
            ),
            None => frame_composer_state(
                provider,
                &self.frame_text(),
                activity == ProviderTerminalActivity::NeedsInput,
            ),
        };
        c.input_ready = Some(
            !c.modal_open
                && !c.occupied
                && (!matches!(provider, "cursor" | "claude")
                    || activity != ProviderTerminalActivity::Working)
                && if provider == "grok" {
                    frame_input_ready(provider, &self.frame_text())
                } else {
                    frame_input_ready(provider, self.input_frame_text())
                },
        );
        c
    }
}
