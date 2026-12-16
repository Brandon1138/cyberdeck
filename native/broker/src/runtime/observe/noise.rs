//! Ordered preview rules in domain/conversation-preview.ts. Inputs have
//! already had whitespace folded, so space-delimited patterns are literal.
use super::space;

fn decor(c: char) -> bool {
    space(c) || "─━═╌╍┄┅┈┉│┃╭╮╰╯┌┐└┘├┤┬┴┼▀▄█▌▐░▒▓".contains(c)
}
pub(super) fn undecorate(line: &str) -> &str {
    line.trim_start_matches(|c| decor(c) || c == '⏺')
        .trim_end_matches(decor)
}
pub(super) fn spinner(c: char) -> bool {
    "*✳✢✻✽✶✷✧✦✱✲✴✵❋✺✹✸●○◐◑◒◓".contains(c) || ('⠀'..='⣿').contains(&c)
}
fn digit(c: char) -> bool {
    c.is_ascii_digit()
}
fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}
fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}
fn begins(s: &str, key: &str) -> bool {
    s.strip_prefix(key)
        .is_some_and(|tail| !tail.starts_with(word))
}
fn any(s: &str, keys: &[&str]) -> bool {
    keys.iter().any(|key| {
        s.match_indices(key).any(|(i, k)| {
            !s[..i].ends_with(word) && (k.ends_with('?') || !s[i + k.len()..].starts_with(word))
        })
    })
}

fn spinning(s: &str) -> bool {
    if s.strip_prefix(spinner).is_some_and(|r| {
        r.trim_start()
            .trim_start_matches(|c: char| c.is_ascii_alphabetic())
            .trim_start()
            .starts_with('…')
    }) || s
        .strip_suffix('…')
        .is_some_and(|r| r.len() >= 3 && r.bytes().all(|b| b.is_ascii_alphabetic()))
    {
        return true;
    }
    let s = s
        .strip_prefix(|c| "*✳✢✻✽✶✷✧✦●○".contains(c) || ('⠀'..='⣿').contains(&c))
        .unwrap_or(s)
        .trim_start();
    s.split_once(" for ").is_some_and(|(verb, time)| {
        verb.bytes().all(|b| b.is_ascii_alphabetic())
            && (verb.len() > 3 && verb.ends_with("ing") || verb.len() > 2 && verb.ends_with("ed"))
            && time.starts_with(digit)
            && time
                .trim_start_matches(digit)
                .trim_start()
                .starts_with(['h', 'm', 's'])
    })
}
fn counter(s: &str, arrow: bool) -> bool {
    let n = s.trim_start_matches(|c| digit(c) || matches!(c, '.' | ','));
    if n.len() == s.len() {
        return false;
    }
    let rest = n
        .trim_start()
        .strip_prefix(['k', 'm', 'K', 'M'])
        .unwrap_or(n);
    (arrow || rest.starts_with(' '))
        && (begins(rest.trim_start(), "token") || begins(rest.trim_start(), "tokens"))
}
fn duration(mut s: &str, brackets: bool) -> bool {
    loop {
        let n = s.trim_start_matches(|c| digit(c) || c == '.');
        if n.len() == s.len() {
            return false;
        }
        let Some(end) = n.trim_start().strip_prefix(['h', 'm', 's']) else {
            return false;
        };
        if brackets && end.trim_start().starts_with(['·', ')']) {
            return true;
        }
        if !end.starts_with(' ') {
            return !brackets && end.is_empty();
        }
        s = end.trim_start();
    }
}
fn tokens(original: &str, s: &str) -> bool {
    original
        .match_indices(['↑', '↓', '⇡', '⇣'])
        .any(|(i, k)| counter(original[i + k.len()..].trim_start(), true))
        || counter(s, false)
        || s.match_indices("% context left").any(|(i, k)| {
            let head = &s[..i];
            head.ends_with(digit)
                && !head.trim_end_matches(digit).ends_with(word)
                && !s[i + k.len()..].starts_with(word)
        })
        || any(
            s,
            &[
                "context left until auto-compact",
                "total cost",
                "total duration",
                "total tokens",
            ],
        )
}
fn status(original: &str, s: &str) -> bool {
    let verb = s
        .strip_suffix('…')
        .or_else(|| s.strip_suffix("..."))
        .unwrap_or(s);
    matches!(
        verb,
        "working" | "thinking" | "loading" | "composing" | "waiting"
    ) || duration(original, false)
        || original
            .match_indices('(')
            .any(|(i, _)| duration(original[i + 1..].trim_start(), true))
        || any(
            s,
            &[
                "thinking with low effort",
                "thinking with medium effort",
                "thinking with high effort",
                "thinking with xhigh effort",
                "thinking with max effort",
                "thinking with ultra effort",
                "esc to interrupt",
                "ctrl+c to stop",
                "ctrl+g to edit",
                "shift+tab to cycle",
                "tab to queue message",
                "ctrl+t to show",
                "ctrl+t to hide",
                "ctrl+r to expand",
                "ctrl+r to retry",
            ],
        )
}
fn banner(original: &str, s: &str) -> bool {
    let mcp = s.match_indices(" mcp server").any(|(i, k)| {
        let head = &s[..i];
        let tail = s[i + k.len()..]
            .strip_prefix('s')
            .unwrap_or(&s[i + k.len()..]);
        head.ends_with(digit)
            && !head.trim_end_matches(digit).ends_with(word)
            && [
                " need authentication",
                " needs authentication",
                " require authentication",
                " requires authentication",
            ]
            .iter()
            .any(|key| begins(tail, key))
    });
    let tip = s.strip_prefix("tips").or_else(|| s.strip_prefix("tip"));
    mcp || s
        .strip_prefix(['▲', '△', '⚠', '✖', '✗'])
        .is_some_and(|r| !r.trim().is_empty())
        || any(s, &["run /mcp"])
        || [
            "cyberdeck",
            "claude code",
            "openai codex",
            "codex cli",
            "cursor agent",
            "antigravity",
            "welcome to",
            "welcome back",
        ]
        .iter()
        .any(|k| begins(s, k))
        || tip.is_some_and(|r| r.starts_with(" for getting") || r.trim_start().starts_with(':'))
        || ["what's new", "try \"", "← for agents", "starting mcp"]
            .iter()
            .any(|k| s.starts_with(k))
        || s.strip_prefix("use /").is_some_and(|r| r.starts_with(word))
        || s.strip_prefix("running ").is_some_and(|r| {
            r.match_indices(" hook")
                .any(|(i, _)| begins(&r[i..], " hook"))
        })
        || original
            .strip_prefix("http://")
            .or_else(|| original.strip_prefix("https://"))
            .is_some_and(|r| !r.is_empty() && !r.contains(space))
        || s.split_once(": ").is_some_and(|(key, r)| {
            !r.is_empty()
                && matches!(
                    key,
                    "model"
                        | "directory"
                        | "workdir"
                        | "account"
                        | "session"
                        | "sandbox"
                        | "approval"
                        | "reasoning effort"
                        | "version"
                        | "provider"
                )
        })
}
fn notice(original: &str, s: &str) -> bool {
    s.strip_prefix(['■', '◼', '▪', '▫', '◾'])
        .is_some_and(|r| !r.trim().is_empty())
        || any(original, &["API Error"])
        || any(
            s,
            &[
                "conversation interrupted",
                "interrupted by user",
                "request cancelled",
                "request canceled",
                "request interrupted",
                "tell the model what to do",
                "auto-compact",
                "no conversation found",
                "usage limit reached",
                "usage limit approaching",
                "rate limit reached",
                "rate limit approaching",
            ],
        )
}
fn permission(s: &str) -> bool {
    let menu = s.strip_prefix(['❯', '›', '>']).unwrap_or(s).trim_start();
    menu.split_once(". ").is_some_and(|(n, answer)| {
        digits(n)
            && (begins(answer, "yes") || begins(answer, "no"))
            && !answer.contains(['.', '!', '?'])
    }) || any(
        s,
        &[
            "do you want to proceed?",
            "would you like to run",
            "would you like to apply",
            "need permission",
            "need approval",
            "needs permission",
            "needs approval",
            "need your permission",
            "need your approval",
            "needs your permission",
            "needs your approval",
            "do you trust the contents of this project?",
            "do you trust the contents of this folder?",
            "esc to cancel",
            "tab to amend",
            "workspace-trust",
            "yes, proceed",
            "yes, and don't ask again",
        ],
    )
}
fn chrome(s: &str) -> bool {
    matches!(
        s.strip_prefix('›').unwrap_or(s).trim_start(),
        "explain this codebase" | "describe a task for a new session" | "ask about this codebase"
    ) || any(
        s,
        &[
            "cursor is waiting for you",
            "add a follow-up",
            "permission mode",
            "plan mode on",
        ],
    ) || begins(s, "composing")
        || s.match_indices("? for shortcuts")
            .any(|(i, _)| begins(&s[i..], "? for shortcuts"))
        || s.strip_suffix('%').is_some_and(digits)
        || s.chars().all(|c| " ·•…⋯".contains(c))
        || s.chars().all(|c| "›❯»▸▹◦>".contains(c))
        || s.len() >= 3
            && ['-', '*', '_']
                .iter()
                .any(|c| s.trim_matches(*c).is_empty())
}

fn tool(original: &str, s: &str) -> Option<&'static str> {
    if s.starts_with('⎿') {
        return Some("tool-output");
    }
    if original.split_once('(').is_some_and(|(name, tail)| {
        tail.contains(')')
            && matches!(
                name,
                "Update"
                    | "Create"
                    | "Read"
                    | "Write"
                    | "Edit"
                    | "Bash"
                    | "Glob"
                    | "Grep"
                    | "Task"
                    | "TodoWrite"
                    | "WebFetch"
                    | "WebSearch"
                    | "Search"
                    | "Fetch"
                    | "List"
            )
    }) {
        return Some("tool-call");
    }
    let stat = s.strip_prefix(['+', '-']).unwrap_or(s).trim_start();
    if stat.split_once(' ').is_some_and(|(n, r)| {
        digits(n)
            && [
                "addition",
                "additions",
                "removal",
                "removals",
                "line",
                "lines",
            ]
            .iter()
            .any(|k| begins(r, k))
    }) {
        return Some("tool-diffstat");
    }
    let verb = s.split(|c| !word(c)).next().unwrap_or_default();
    if begins(s, "updated todo list")
        || begins(s, "updated plan")
        || s.split_whitespace().count() <= 6
            && !s.ends_with(['.', '!', '?', ':'])
            && s.contains(digit)
            && matches!(
                verb,
                "ran"
                    | "running"
                    | "read"
                    | "reading"
                    | "wrote"
                    | "writing"
                    | "edited"
                    | "editing"
                    | "searched"
                    | "searching"
                    | "listed"
                    | "listing"
                    | "fetched"
                    | "fetching"
                    | "executed"
                    | "executing"
                    | "called"
                    | "calling"
                    | "applied"
                    | "applying"
            )
    {
        return Some("tool-summary");
    }
    None
}

pub fn line_noise_reason(line: &str, terminal: bool) -> Option<&'static str> {
    let original = undecorate(line);
    if original.is_empty() {
        return Some("chrome");
    }
    let lower = original.to_ascii_lowercase();
    let s = lower.as_str();
    if spinning(s) {
        return Some("spinner");
    }
    if tokens(original, s) {
        return Some("tokens");
    }
    if status(original, s) {
        return Some("status");
    }
    if banner(original, s) {
        return Some("banner");
    }
    if notice(original, s) {
        return Some("notice");
    }
    if permission(s) {
        return Some("permission");
    }
    if chrome(s) {
        return Some("chrome");
    }
    if s.contains('|') && s.chars().all(|c| " :|-".contains(c)) {
        return Some("table-rule");
    }
    if let Some(reason) = tool(original, s) {
        return Some(reason);
    }
    s.strip_prefix(|c| "›❯»".contains(c) || terminal && c == '>')
        .filter(|r| !r.trim().is_empty())
        .map(|_| "prompt-echo")
}
