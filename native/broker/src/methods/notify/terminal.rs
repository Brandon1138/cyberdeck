//! Recovery fallback for a wait without a completion receipt. Keep the order
//! of plainTerminalLines, isTerminalChrome and isUserPromptLine in terminal-replay.ts.
fn whitespace(c: char) -> bool {
    c == '\u{feff}' || c.is_whitespace() && c != '\u{85}'
}

fn plain(frame: &str) -> String {
    let mut out = String::new();
    let mut input = frame;
    while let Some(c) = input.chars().next() {
        input = &input[c.len_utf8()..];
        if c != '\x1b' {
            match c {
                '\r' => out.push('\n'),
                '\t' | '\n' => out.push(c),
                '\x00'..='\x1f' | '\x7f' => {}
                _ => out.push(c),
            }
            continue;
        }
        let bytes = input.as_bytes();
        match bytes.first() {
            Some(b']') => {
                let body = &input[1..];
                let end = body
                    .find('\x07')
                    .map(|i| i + 1)
                    .into_iter()
                    .chain(body.find("\x1b\\").map(|i| i + 2))
                    .min();
                input = end.map_or(body, |i| &body[i..]);
            }
            Some(b'[') => {
                let mut i = 1;
                while matches!(bytes.get(i), Some(b'0'..=b'?')) {
                    i += 1;
                }
                while matches!(bytes.get(i), Some(b' '..=b'/')) {
                    i += 1;
                }
                if let Some(b'@'..=b'~') = bytes.get(i) {
                    if matches!(bytes[i], b'C' | b'G') && bytes[1..i].iter().all(u8::is_ascii_digit)
                    {
                        out.push(' ');
                    }
                    input = &input[i + 1..];
                } else {
                    input = &input[1..];
                }
            }
            Some(b'(' | b')') if matches!(bytes.get(1), Some(b'0'..=b'9' | b'A'..=b'Z')) => {
                input = &input[2..]
            }
            Some(b'@'..=b'_') => input = &input[1..],
            _ => {}
        }
    }
    out
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn chrome(line: &str) -> bool {
    let lower = line
        .trim_matches(|c| whitespace(c) || "─━═╭╰│┌└┐┘▀▄".contains(c))
        .to_ascii_lowercase();
    let s = lower.as_str();
    if matches!(
        s,
        "" | "›"
            | "❯"
            | ">"
            | "working"
            | "working…"
            | "working..."
            | "tab to queue message"
            | "https://chatgpt.com/codex?app-landing-page=true"
    ) {
        return true;
    }
    let suggestion = s.strip_prefix('›').unwrap_or(s).trim_start();
    matches!(
        suggestion,
        "explain this codebase" | "describe a task for a new session" | "ask about this codebase"
    ) || [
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
    .any(|k| s.starts_with(k))
        || s.strip_prefix("tip:").is_some_and(|tip| {
            ["use", "try the desktop app", "paste an image with ctrl+v"]
                .iter()
                .any(|k| tip.trim_start().starts_with(k))
        })
        || s.strip_prefix("running ")
            .is_some_and(|r| r.contains(" hook"))
        || s.strip_prefix("? for shortcuts")
            .is_some_and(|r| !r.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
        || s.strip_suffix("% context left").is_some_and(digits)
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
        .any(|k| s.contains(k))
        || s.ends_with("composing")
        || s.strip_suffix(" tokens")
            .and_then(|r| r.rsplit_once("composing "))
            .is_some_and(|(_, n)| digits(n))
        || s.match_indices("composer ")
            .any(|(i, k)| s[i + k.len()..].starts_with(|c: char| c.is_ascii_digit()))
        || s.split_once("gemini ").is_some_and(|(_, r)| {
            [" · low", " · medium", " · high"]
                .iter()
                .any(|k| r.ends_with(k))
        })
        || ["worked for ", "cogitated for ", "reasoned for "]
            .iter()
            .any(|k| {
                s.strip_prefix(k)
                    .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
            })
}

pub(super) fn preview(s: &str) -> String {
    let frame = s.rsplit("\x1b[2J").next().unwrap_or_default();
    let mut lines = plain(frame)
        .split('\n')
        .map(|raw| {
            raw.split(whitespace)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    lines.dedup();
    lines.retain(|line| !chrome(line));
    let after = lines
        .iter()
        .rposition(|line| {
            ["› ", "❯ ", "> "].iter().any(|k| line.starts_with(k))
                && !line.to_ascii_lowercase().starts_with("> plan mode:")
        })
        .map_or(0, |i| i + 1);
    if after == lines.len() {
        "No useful provider output yet".into()
    } else {
        lines[after..].join("\n")
    }
}
