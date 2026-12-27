use super::*;
const BORDERS: &str = "│┃┆┊║▌▏▕";
pub(super) fn divider(s: &str) -> bool {
    s.chars().all(|c| "─━═╭╮╰╯┌┐└┘".contains(c))
}
pub(super) fn prompt<'a>(provider: &str, line: &'a str) -> Option<&'a str> {
    let s = match provider {
        "codex" => line.strip_prefix('›'),
        "claude" => line.strip_prefix('❯'),
        "antigravity" => line.strip_prefix('>'),
        "cursor" => line.strip_prefix(['→', '›', '❯']),
        _ => None,
    }?;
    (s.is_empty() || s.starts_with(char::is_whitespace)).then(|| s.trim_start())
}
pub(super) fn boxed(line: &str, require_end: bool) -> Option<&str> {
    let border = |c| BORDERS.contains(c);
    let s = line
        .strip_prefix(border)?
        .trim_start()
        .strip_prefix(['›', '❯', '>'])?;
    Some(
        match s.strip_suffix(border) {
            Some(body) => body,
            None if require_end => return None,
            None => s,
        }
        .trim(),
    )
}
fn placeholder(body: &str) -> bool {
    let s = body.to_ascii_lowercase();
    matches!(
        s.as_str(),
        "explain this codebase"
            | "describe a task for a new session"
            | "ask about this codebase"
            | "plan, search, build anything"
            | "add a follow-up"
    ) || s.starts_with("try \"")
        || s.starts_with("try “")
        || s.starts_with("plan mode:")
        || s.starts_with("auto mode:")
        || s.starts_with("accept edits mode:")
        || s.split_once(' ').is_some_and(|(verb, object)| {
            matches!(verb, "ask" | "message" | "tell")
                && ["codex", "claude", "cursor", "gemini"]
                    .iter()
                    .any(|m| starts_word(object, m))
        })
        || s.strip_prefix('/')
            .and_then(|v| v.split_once(" for "))
            .is_some_and(|(c, _)| !c.is_empty() && !c.contains(char::is_whitespace))
}
fn claude_footer(s: &str) -> bool {
    let s = s.trim_start_matches(['⏵', '⏸']).trim_start();
    [
        "bypass permissions on",
        "accept edits on",
        "plan mode on",
        "auto mode on",
    ]
    .iter()
    .any(|prefix| starts_word(s, prefix))
        && s.contains("shift+tab")
}
/// Remote Control adds its own status row under Claude's mode footer. It links
/// to the session and never carries a mode, a draft or a question.
pub(crate) fn claude_remote_status(s: &str) -> bool {
    s.strip_prefix("/rc").is_some_and(|rest| {
        let state = rest.trim_start();
        state.is_empty()
            || state.len() < rest.len()
                && state
                    .trim_end_matches(['…', '.'])
                    .chars()
                    .all(|c| c.is_ascii_lowercase())
    })
}
fn codex_model(s: &str, strict: bool) -> bool {
    let mut parts = s.split_whitespace();
    let allowed = |s: &str| !s.is_empty() && s.chars().all(|c| word(c) || ".-".contains(c));
    // Codex prints an ID (gpt-5.6-sol) or a display name (GPT-6.3 Astra).
    let head: Vec<_> = parts.by_ref().take(5).take_while(|s| *s != "·").collect();
    let [model, name @ .., effort] = head.as_slice() else {
        return false;
    };
    if name.len() > 2
        || !name.iter().all(|s| allowed(s))
        || s.split_whitespace().nth(head.len()) != Some("·")
    {
        return false;
    }
    (model.strip_prefix("gpt-").is_some_and(allowed)
        || model
            .strip_prefix('o')
            .and_then(|v| v.strip_prefix(['1', '3', '4']))
            .is_some_and(|t| t.is_empty() || t.strip_prefix('-').is_some_and(allowed)))
        && matches!(
            *effort,
            "minimal"
                | "low"
                | "medium"
                | "high"
                | "xhigh"
                | "max"
                | "ultra"
                | "persistent"
                | "default"
        )
        && (!strict
            || parts
                .next()
                .is_some_and(|s| s.starts_with(['/', '~']) || cursor::windows_path(s)))
}
pub(super) fn footer(provider: &str, s: &str, strict: bool) -> bool {
    let s = s.to_ascii_lowercase();
    if starts_word(&s, "? for shortcuts") {
        return true;
    }
    match provider {
        "claude" => claude_footer(&s) || (!strict && s == "tab to queue message"),
        "codex" => {
            let rest = s.trim_start_matches(|c: char| c.is_ascii_digit());
            let numeric =
                s.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | ','));
            let meter = numeric.strip_prefix(['k', 'm']).unwrap_or(numeric);
            (rest.len() < s.len() && starts_word(rest, "% context left"))
                || starts_word(&s, "← for agents")
                || codex_model(&s, strict)
                || (!strict && s.starts_with("tab to queue"))
                || (strict
                    && numeric.len() < s.len()
                    && [" used", " token used", " tokens used"]
                        .iter()
                        .any(|m| starts_word(meter, m)))
        }
        _ => false,
    }
}
fn draft_footer(s: &str) -> bool {
    [
        "% context left",
        "tab to queue",
        "? for shortcuts",
        "again to quit",
        "to edit previous message",
        "reverse-i-search",
        "plan mode",
        "ide context",
        "⚠",
        "·",
    ]
    .iter()
    .any(|p| s.contains(p))
        || ["token used", "tokens used", "for agents"]
            .iter()
            .any(|m| contains_word(s, m))
        || s.match_indices(" used").any(|(i, _)| {
            s[..i]
                .trim_end_matches(['k', 'm'])
                .ends_with(|c: char| c.is_ascii_digit())
                && starts_word(&s[i..], " used")
        })
}
pub fn frame_input_ready(provider: &str, frame: &str) -> bool {
    if provider == "grok" {
        return frame.trim_end().lines().next_back().map(str::trim) == Some("Grok>");
    }
    if !matches!(provider, "codex" | "claude" | "cursor" | "antigravity") {
        return false;
    }
    let lines: Vec<_> = frame.split('\n').collect();
    if lines.iter().any(|s| {
        let v = s.trim();
        v.strip_suffix("...")
            .or_else(|| v.strip_suffix('…'))
            .unwrap_or(v)
            .eq_ignore_ascii_case("loading")
    }) {
        return false;
    }
    if provider == "cursor"
        && let Some((body, working)) = cursor::composer(&lines)
    {
        return !working && (body.is_empty() || placeholder(body));
    }
    let mut has_footer = false;
    for raw in bottom(provider, &lines) {
        let s = raw.trim();
        let boxed = boxed(s, true);
        if let Some(content) = boxed.or_else(|| prompt(provider, s)) {
            return (content.is_empty() || placeholder(content))
                && (boxed.is_some() || has_footer || provider == "cursor");
        }
        if divider(s) || provider == "claude" && claude_remote_status(s) {
            continue;
        }
        if footer(provider, s, true) {
            has_footer = true;
            continue;
        }
        return false;
    }
    false
}
fn bottom<'a>(provider: &str, lines: &'a [&'a str]) -> impl Iterator<Item = &'a str> {
    let first = lines.len().saturating_sub(200);
    let end = if provider == "cursor" {
        cursor::footer_start(lines)
    } else {
        lines.len()
    };
    lines[first.min(end)..end].iter().copied().rev()
}
fn bare<'a>(provider: &str, lines: &'a [&'a str]) -> Option<&'a str> {
    if provider == "cursor"
        && let Some((s, _)) = cursor::composer(lines)
    {
        return Some(s);
    }
    let mut continued = 0;
    for raw in bottom(provider, lines) {
        let s = raw.trim();
        if let Some(content) = prompt(provider, s) {
            return Some(content);
        }
        if divider(s) || provider == "claude" && claude_remote_status(s) {
            continue;
        }
        let lower = s.to_ascii_lowercase();
        if starts_word(&lower, "? for shortcuts")
            || provider == "codex" && draft_footer(&lower)
            || provider == "claude" && (claude_footer(&lower) || lower == "tab to queue message")
        {
            continue;
        }
        if provider == "codex" && raw.starts_with(char::is_whitespace) && continued < 12 {
            continued += 1;
            continue;
        }
        break;
    }
    None
}
pub fn frame_composer_state(provider: &str, frame: &str, modal_open: bool) -> ComposerObservation {
    let lines: Vec<_> = frame.split('\n').collect();
    let empty = ComposerObservation {
        modal_open,
        ..Default::default()
    };
    let read = |s: &str| {
        if s.is_empty() || placeholder(s) {
            return empty.clone();
        }
        let s = crate::jsjson::utf16_slice(s, 0, Some(120));
        ComposerObservation {
            occupied: true,
            evidence: Some(s.clone()),
            content: Some(s),
            ..empty.clone()
        }
    };
    if provider == "grok" {
        if !modal_open
            && let Some(line) = frame.trim_end().lines().next_back()
            && let Some(content) = line.trim().strip_prefix("Grok> ")
        {
            return read(content);
        }
        return empty;
    }
    let prompt = if modal_open {
        None
    } else {
        bare(provider, &lines)
    };
    if let Some(s) = prompt {
        let draft = read(s);
        // A blank Claude prompt can coexist with queued text. Preserve
        // actual draft content for verification, then check queue hints
        // before declaring the field empty.
        if provider != "claude" || draft.occupied {
            return draft;
        }
    }
    let scan = || lines.iter().rev().take(200).map(|s| s.trim());
    if matches!(provider, "codex" | "claude") {
        let hint = scan()
            .find(|line| {
                if provider == "claude" {
                    line.eq_ignore_ascii_case("tab to queue message")
                } else {
                    line.get(..12)
                        .is_some_and(|s| s.eq_ignore_ascii_case("tab to queue"))
                        && !line[12..].starts_with(word)
                }
            })
            .or_else(|| {
                (provider == "claude")
                    .then(|| {
                        scan().find(|line| {
                            line.split_once(' ').is_some_and(|(n, rest)| {
                                digits(n)
                                    && (rest.eq_ignore_ascii_case("queued message")
                                        || rest.eq_ignore_ascii_case("queued messages"))
                            })
                        })
                    })
                    .flatten()
            });
        if let Some(line) = hint {
            return ComposerObservation {
                occupied: true,
                evidence: Some(line.into()),
                ..empty
            };
        }
    }
    if prompt.is_some() {
        return empty;
    }
    if let Some(s) = scan().find_map(|s| boxed(s, false)) {
        return read(s);
    }
    empty
}
pub fn terminal_composer_state(
    provider: &str,
    replay: &str,
    modal_open: Option<bool>,
) -> ComposerObservation {
    let modal = modal_open.unwrap_or_else(|| {
        provider_terminal_activity(provider, replay) == ProviderTerminalActivity::NeedsInput
    });
    let mut screen = InputScreen::new();
    screen.append(replay);
    if let Some(screen) = screen.snapshot() {
        return frame_composer_state(provider, &screen.text, modal);
    }
    let frame = &replay[replay.rfind("\x1b[2J").unwrap_or(0)..];
    frame_composer_state(provider, &plain_terminal_text(frame), modal)
}
