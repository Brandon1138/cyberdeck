use super::*;
pub fn plain_terminal_lines(plain: &str) -> Vec<String> {
    let mut lines: Vec<String> = plain
        .split('\n')
        .map(collapse)
        .filter(|s| !s.is_empty())
        .collect();
    lines.dedup();
    lines
}
pub(super) fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
pub fn terminal_lines(replay: &str) -> Vec<String> {
    plain_terminal_lines(&plain_terminal_text(replay))
}
pub fn last_terminal_title(replay: &str) -> Option<String> {
    let mut title = None;
    osc_evidence(replay, 0, |s, _| {
        if let Some(t) = s.strip_prefix("0;")
            && !t.contains('\x1b')
        {
            title = Some(t.to_owned())
        }
    });
    title
}
pub fn last_braille_index(s: &str) -> i64 {
    s.rfind(braille).map_or(-1, |i| units(&s[..i]) as i64)
}
pub fn terminal_token_count(replay: &str) -> Option<u64> {
    plain_token_count(&plain_terminal_text(replay))
}
pub fn plain_token_count(mut s: &str) -> Option<u64> {
    let mut last = None;
    while let Some(i) = s.find(|c: char| c.is_ascii_digit()) {
        s = &s[i..];
        let mut n = s
            .bytes()
            .take_while(|c| c.is_ascii_digit() || *c == b',')
            .count();
        if s[n..].starts_with('.') && s.as_bytes().get(n + 1).is_some_and(u8::is_ascii_digit) {
            n += 1 + s[n + 1..].bytes().take_while(u8::is_ascii_digit).count();
        }
        let number = &s[..n];
        s = &s[n..];
        let suf = s.trim_start();
        let (mult, tail) = match suf.as_bytes().first() {
            Some(b'm' | b'M') => (1_000_000., &suf[1..]),
            Some(b'k' | b'K') => (1000., &suf[1..]),
            _ => (1., s),
        };
        if !tail.starts_with(char::is_whitespace) {
            continue;
        }
        let token = tail.trim_start();
        if token.len() < 5 || !token.as_bytes()[..5].eq_ignore_ascii_case(b"token") {
            continue;
        }
        let rest = &token[5..];
        if rest
            .strip_prefix(['s', 'S'])
            .unwrap_or(rest)
            .starts_with(word)
        {
            continue;
        }
        if let Ok(value) = number.replace(',', "").parse::<f64>()
            && value.is_finite()
        {
            last = Some((value * mult).round() as u64);
        }
    }
    last
}
pub fn truncate_result(s: &str, max_chars: usize) -> String {
    let max = max_chars.clamp(200, 4000);
    let len = crate::jsjson::utf16_len(s);
    if len <= max {
        return s.into();
    }
    let marker = format!("\n\n[elided; original length: {len} characters]");
    crate::jsjson::utf16_slice(s, 0, Some((max - marker.len()) as isize)) + &marker
}
pub fn compact_frame_result(frame: &str, max_chars: usize) -> String {
    truncate_result(&frame_fallback_result(frame), max_chars)
}
pub fn compact_terminal_result(replay: &str, max_chars: usize) -> String {
    truncate_result(&terminal_fallback_result(replay), max_chars)
}
pub fn terminal_fallback_result(replay: &str) -> String {
    frame_fallback_result(&plain_terminal_text(
        &replay[replay.rfind("\x1b[2J").unwrap_or(0)..],
    ))
}
pub fn frame_fallback_result(frame: &str) -> String {
    let lines = plain_terminal_lines(frame);
    if lines.first().is_some_and(|s| s == "Grok Build response")
        && lines.last().is_some_and(|s| s == "Grok>")
    {
        return if lines.len() == 2 {
            "No useful provider output yet".into()
        } else {
            lines[1..lines.len() - 1].join("\n")
        };
    }
    let mut out = vec![];
    for line in lines {
        if chrome(&line) {
            continue;
        }
        if line
            .strip_prefix(['›', '❯', '>'])
            .is_some_and(|s| s.starts_with(' ') && !s.trim().is_empty())
            && !line.to_ascii_lowercase().starts_with("> plan mode:")
        {
            out.clear()
        } else {
            out.push(line)
        }
    }
    if out.is_empty() {
        "No useful provider output yet".into()
    } else {
        out.join("\n")
    }
}
fn chrome(line: &str) -> bool {
    let line = line
        .trim_matches(|c: char| c.is_whitespace() || "─━═╭╰│┌└┐┘▀▄".contains(c))
        .to_ascii_lowercase();
    let s = line.as_str();
    if matches!(
        s,
        "" | "›"
            | "❯"
            | ">"
            | "working"
            | "working…"
            | "working..."
            | "https://chatgpt.com/codex?app-landing-page=true"
            | "tab to queue message"
    ) || starts_word(s, "? for shortcuts")
        || s.strip_suffix("% context left").is_some_and(digits)
        || [
            "cyberdeck",
            "claude code",
            "openai codex",
            "tips for getting",
            "what's new",
            "use /skills",
            "try \"",
            "← for agents",
            "starting mcp",
            "no output yet",
            "model: ",
            "directory: ",
        ]
        .iter()
        .any(|p| s.starts_with(p))
        || s.strip_prefix("tip:").is_some_and(|t| {
            ["use", "try the desktop app", "paste an image with ctrl+v"]
                .iter()
                .any(|p| t.trim_start().starts_with(p))
        })
        || (s.starts_with("running ") && s.contains(" hook"))
        || [
            "esc to interrupt",
            "ctrl+g to edit",
            "ctrl+c to stop",
            "permission mode",
            "plan mode on",
            "shift+tab to cycle",
            "add a follow-up",
            "cursor is waiting for you",
        ]
        .iter()
        .any(|m| s.contains(m))
        || s.ends_with("composing")
        || s.rsplit_once("composing ")
            .is_some_and(|(_, t)| t.strip_suffix(" tokens").is_some_and(digits))
        || s.split("composer ")
            .skip(1)
            .any(|s| s.as_bytes().first().is_some_and(u8::is_ascii_digit))
        || (s.contains("gemini ")
            && [" · low", " · medium", " · high"]
                .iter()
                .any(|p| s.ends_with(p)))
        || ["worked for ", "cogitated for ", "reasoned for "]
            .iter()
            .any(|p| {
                s.strip_prefix(p)
                    .is_some_and(|x| x.as_bytes().first().is_some_and(u8::is_ascii_digit))
            })
    {
        return true;
    }
    matches!(
        s.trim_start_matches('›').trim_start(),
        "explain this codebase" | "describe a task for a new session" | "ask about this codebase"
    )
}
