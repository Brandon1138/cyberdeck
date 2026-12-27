use super::{ProviderTerminalActivity::*, *};

pub fn provider_terminal_activity(provider: &str, replay: &str) -> ProviderTerminalActivity {
    if provider == "antigravity" && antigravity_review(&plain_terminal_text(replay)).is_some() {
        return NeedsInput;
    }
    if provider == "grok" {
        return grok_status(&plain_terminal_text(replay));
    }
    let mut screen = InputScreen::new();
    screen.append(replay);
    let mut spinning = -1;
    let mut waiting = -1;
    osc_evidence(replay, 0, |body, pos| {
        if let Some(title) = body.strip_prefix("0;")
            && !title.contains('\x1b')
        {
            spinning = if title.starts_with(braille) { pos } else { -1 }
        }
        if body == WAIT {
            waiting = pos
        }
    });
    activity(provider, screen.snapshot(), spinning, waiting)
}
pub fn marker_terminal_activity(provider: &str, digest: &ReplayDigest) -> ProviderTerminalActivity {
    if provider == "antigravity" && antigravity_review(&digest.frame_text()).is_some() {
        return NeedsInput;
    }
    if provider == "grok" {
        return grok_status(&digest.frame_text());
    }
    let spinning = if digest.last_title().is_some_and(|s| s.starts_with(braille)) {
        digest.title_position()
    } else {
        -1
    };
    activity(
        provider,
        digest.current_screen(),
        spinning,
        digest.waiting_notification_position(),
    )
}
// The ACP host is line-oriented and quotes control characters and status markers in tool
// and assistant text. A wide character can make a column projection inconclusive, but it
// cannot change the final protocol line. Never search older output for a readiness cue.
fn grok_status(frame: &str) -> ProviderTerminalActivity {
    match frame.trim_end().lines().next_back().map(str::trim) {
        Some("Grok Build working") => Working,
        Some("Grok Build permission") => NeedsInput,
        Some(line) if line == "Grok>" || line.starts_with("Grok> ") => AwaitingInput,
        _ => Unknown,
    }
}
fn activity(
    provider: &str,
    screen: Option<&RenderedTerminalScreen>,
    spinning: i64,
    notification: i64,
) -> ProviderTerminalActivity {
    if !matches!(provider, "claude" | "codex" | "cursor" | "antigravity") {
        return Unknown;
    }
    let Some(screen) = screen else { return Unknown };
    let text = &screen.text;
    let blocked = dialogs::blocked_byte(provider, text).map_or(-1, |i| {
        let at = units(&text[..i]);
        let line = text[i..].split('\n').next().unwrap_or("");
        screen.written_at(at, at + units(line))
    });
    let mut working = -1;
    let mut waiting = -1;
    let mut pos = 0;
    for row in text.split('\n') {
        let end = pos + units(row);
        let line = dialogs::trim_border(row);
        if !line.is_empty() {
            if is_working(provider, line) {
                working = working.max(screen.written_at(pos, end))
            }
            if is_waiting(provider, line) {
                waiting = waiting.max(screen.written_at(pos, end))
            }
        }
        pos = end + 1;
    }
    if provider == "cursor"
        && let Some((body, busy)) = cursor::composer(&text.split('\n').collect::<Vec<_>>())
    {
        if blocked >= 0 {
            return NeedsInput;
        }
        if busy || working >= 0 {
            return Working;
        }
        if !picker(body) {
            return AwaitingInput;
        }
    }
    if working < 0 {
        waiting = waiting.max(composer_position(provider, screen))
    }
    if blocked > working.max(waiting) {
        return NeedsInput;
    }
    if provider == "cursor" && notification > screen.cleared_at {
        waiting = waiting.max(notification)
    }
    if matches!(provider, "codex" | "claude") && spinning > screen.cleared_at {
        working = working.max(spinning)
    }
    if blocked > working.max(waiting) {
        NeedsInput
    } else if waiting > working {
        AwaitingInput
    } else if working >= 0 {
        Working
    } else {
        Unknown
    }
}
fn is_working(provider: &str, line: &str) -> bool {
    let spinner = |c| braille(c) || "✻✽✶✢✳".contains(c);
    if provider != "cursor"
        && !line.starts_with(spinner)
        && !line.starts_with(['W', 'w', 'e', 'E', '•'])
    {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    let s = lower.as_str();
    if provider == "cursor" {
        return cursor::working(s);
    }
    let after = |s: &str, words: &[&str]| {
        s.starts_with(char::is_whitespace) && words.iter().any(|w| starts_word(s.trim_start(), w))
    };
    if provider == "antigravity" {
        return s.strip_prefix(braille).is_some_and(|t| {
            after(
                t,
                &[
                    "thinking",
                    "working",
                    "composing",
                    "generating",
                    "running",
                    "searching",
                    "reading",
                ],
            )
        });
    }
    if provider == "codex"
        && s.strip_prefix('•').is_some_and(|t| {
            after(
                t,
                &[
                    "working",
                    "thinking",
                    "compacting",
                    "reconnecting",
                    "running",
                    "searching",
                ],
            )
        })
        && contains_word(s, "esc to interrupt")
    {
        return true;
    }
    let rest = s.strip_prefix(spinner);
    if rest
        .is_some_and(|t| t.starts_with(char::is_whitespace) && contains_word(t, "esc to interrupt"))
    {
        return true;
    }
    if let Some(t) = s.strip_prefix("esc to interrupt") {
        return t.is_empty() || t.trim_start().starts_with(['·', ')']);
    }
    if let Some(t) = rest.unwrap_or(s).trim_start().strip_prefix("working") {
        let t = t
            .strip_prefix('…')
            .or_else(|| t.strip_prefix("..."))
            .unwrap_or(t);
        return t.is_empty()
            || t.starts_with(char::is_whitespace) && t.trim_start().starts_with(['(', '*', '·']);
    }
    false
}
fn is_waiting(provider: &str, line: &str) -> bool {
    match provider {
        "cursor" => {
            line.eq_ignore_ascii_case("no matches")
                || ["/run-everything", "/model [filter]"].iter().any(|p| {
                    line.to_ascii_lowercase()
                        .strip_prefix(p)
                        .is_some_and(|t| t.is_empty() || t.starts_with(char::is_whitespace))
                })
        }
        "antigravity" => {
            let lower = line.to_ascii_lowercase();
            starts_word(&lower, "? for shortcuts")
                || lower.starts_with("> plan mode:")
                || lower.starts_with("> auto mode:")
                || lower.starts_with("> accept edits mode:")
        }
        _ => false,
    }
}
pub(super) fn numbered(s: &str) -> bool {
    let tail = s.trim_start_matches(|c: char| c.is_ascii_digit());
    s.len() > tail.len()
        && tail
            .strip_prefix(['.', ')'])
            .is_some_and(|t| t.starts_with(char::is_whitespace))
}
fn picker(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    numbered(&s)
        || starts_word(&s, "yes")
        || s.starts_with("no ")
        || s.starts_with("no, ")
        || s.starts_with("upgrade your plan")
}
fn composer_position(provider: &str, screen: &RenderedTerminalScreen) -> i64 {
    let rows: Vec<_> = screen.text.split('\n').filter(|s| !s.is_empty()).collect();
    let end = if provider == "cursor" {
        cursor::footer_start(&rows)
    } else {
        rows.len()
    };
    let mut foot = false;
    for row in rows[..end].iter().rev() {
        let line = row.trim();
        let boxed = composer::boxed(line, true);
        if let Some(content) = boxed.or_else(|| composer::prompt(provider, line)) {
            if picker(content) || boxed.is_none() && !foot && provider != "cursor" {
                return -1;
            }
            let i = row.as_ptr() as usize - screen.text.as_ptr() as usize;
            let at = units(&screen.text[..i]);
            return screen.written_at(at, at + units(row));
        }
        if !line.is_empty() && composer::divider(line)
            || provider == "claude" && composer::claude_remote_status(line)
        {
            continue;
        }
        if composer::footer(provider, line, false) {
            foot = true;
            continue;
        }
        return -1;
    }
    -1
}
