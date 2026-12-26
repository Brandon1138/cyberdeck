use super::*;
pub(super) fn trim_border(line: &str) -> &str {
    line.trim_matches(|c: char| c.is_whitespace() || "│┃┆┊║▌▏▕╭╮╰╯┌┐└┘├┤┬┴┼─═━┈".contains(c))
}
fn affordance(line: &str) -> bool {
    let mut blocking = false;
    for segment in line.split(['·', '•', '│', '┃', '║']) {
        let segment = segment.trim();
        let mut words = segment
            .strip_suffix('.')
            .unwrap_or(segment)
            .split_whitespace();
        let key = match words.next() {
            Some("press") => words.next(),
            key => key,
        };
        let Some(key) = key else { return false };
        let arrow = |s: &str| matches!(s, "←" | "→" | "↑" | "↓");
        let confirm = matches!(key, "enter" | "return" | "arrow" | "arrows")
            || arrow(key)
            || key
                .split_once('/')
                .is_some_and(|(x, y)| arrow(x) && arrow(y));
        if !(confirm
            || matches!(key, "esc" | "escape" | "tab" | "shift+tab" | "space")
            || key.strip_prefix("ctrl+").is_some_and(|s| !s.is_empty()))
            || words.next() != Some("to")
        {
            return false;
        }
        let mut count = 0;
        for word in words {
            if count == 0
                && confirm
                && matches!(
                    word,
                    "confirm"
                        | "continue"
                        | "select"
                        | "submit"
                        | "accept"
                        | "change"
                        | "choose"
                        | "cycle"
                )
            {
                blocking = true
            }
            count += 1;
            if count > 3 || word.contains(['.', ',', ';', ':', '!', '?']) {
                return false;
            }
        }
        if count == 0 {
            return false;
        }
    }
    blocking
}
fn context(s: &str) -> bool {
    s.split(['\n', '\r']).any(|line| {
        line.matches(['│', '┃', '║']).take(2).count() == 2
            || line.contains("[ ]")
            || line.trim_end().ends_with("trust?")
            || line
                .trim_start()
                .strip_prefix(['❯', '›', '→'])
                .is_some_and(|rest| {
                    let s = rest.trim_start();
                    rest.len() > s.len()
                        && (activity::numbered(s) || starts_word(s, "yes") || starts_word(s, "no"))
                })
    })
}
fn after_number(s: &str) -> Option<&str> {
    let rest = s.trim_start_matches(|c: char| c.is_ascii_digit());
    (rest.len() != s.len())
        .then(|| rest.strip_prefix('.'))
        .flatten()
}
fn selected(s: &str, glyph: char) -> Option<&str> {
    s.strip_prefix(glyph)
        .or_else(|| after_number(s))
        .map(str::trim_start)
}
fn cursor_box(s: &str) -> bool {
    let mut cells = s.split('│');
    if !cells.next().is_some_and(|s| s.trim().is_empty()) {
        return false;
    }
    let next = |cells: &mut std::str::Split<'_, char>| {
        cells
            .next()
            .map(|s| s.trim().trim_start_matches(['→', '▶']).trim().to_owned())
    };
    let Some(first) = next(&mut cells) else {
        return false;
    };
    let mut rows = vec![];
    for _ in 0..4 {
        if !cells.next().is_some_and(|s| s.trim().is_empty()) {
            break;
        }
        if let Some(row) = next(&mut cells)
            && !row.is_empty()
        {
            rows.push(row);
        }
    }
    (first == "[a] trust this workspace" && rows.first().is_some_and(|s| s == "[q] quit"))
        || first == "ready to build?"
            && rows.starts_with(&[
                "1. yes, build locally (b)".into(),
                "2. yes, build in cloud (c)".into(),
                "3. no, propose changes (p or esc)".into(),
            ])
}
fn within(text: &str, from: usize, to: usize, bound: usize) -> bool {
    to >= from && to - from <= bound * 3 && units(&text[from..to]) <= bound
}
/// File decisions in interactive Auto require a complete, current two-row menu.
/// Text from the diff cannot turn this into a workspace or MCP approval.
pub(crate) fn antigravity_review(text: &str) -> Option<(usize, &str, &'static str, &'static str)> {
    let end = text.trim_end();
    let (body, footer) = end.rsplit_once("esc to cancel")?;
    if footer.len() > 1440
        || units(footer) > 360
        || !footer.ends_with("⚑ 1 needs you · alt+[ agents")
        || footer.contains('>')
        || footer.contains("? for shortcuts")
        || footer.chars().any(braille)
    {
        return None;
    }
    for (heading, yes, no, controls) in [
        (
            "Allow access to this file?",
            "Yes, allow access",
            "No, deny access",
            "",
        ),
        (
            "Accept this file edit?",
            "Yes, accept this change",
            "No, reject this change",
            " · f full diff",
        ),
    ] {
        let Some(at) = body.rfind(heading) else {
            continue;
        };
        if body.len() - at > 1400 {
            continue;
        }
        let menu = body[at..].split_whitespace().collect::<Vec<_>>().join(" ");
        if menu != format!("{heading} > 1. {yes} 2. {no} ↑/↓ Navigate{controls}") {
            continue;
        }
        let before = &body[..at];
        let start = before.char_indices().rev().nth(649).map_or(0, |(i, _)| i);
        let anchor = if heading.starts_with("Allow") {
            "File access"
        } else {
            "Edit file"
        };
        let from = before[start..].rfind(anchor).map_or(start, |i| start + i);
        return Some((at, &text[from..body.len() + "esc to cancel".len()], yes, no));
    }
    None
}
/// Return a byte index internally, translating to stream coordinates only for consumers.
pub(super) fn blocked_byte(provider: &str, text: &str) -> Option<usize> {
    if let Some(dialog) = folder_dialog(provider, text) {
        // A selected menu row can otherwise be mistaken for a draft.
        return text[..dialog.end]
            .char_indices()
            .next_back()
            .map(|(i, _)| i);
    }
    if provider == "antigravity"
        && let Some((at, ..)) = antigravity_review(text)
    {
        return Some(at);
    }
    if provider == "grok" {
        return text
            .trim_end()
            .strip_suffix("Grok Build permission")
            .map(str::len);
    }
    let lower = text.to_ascii_lowercase();
    let mut last = None;
    let mut command = None;
    let mut approval = None;
    let mut proceed = None;
    let mut folder = None;
    let mut hooks = None;
    let mut directory = None;
    let mut pos = 0;
    for raw in lower.split(['\r', '\n']) {
        let offset = pos;
        pos += raw.len() + 1;
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        let start = offset + raw.len() - raw.trim_start().len();
        let end = start + s.len();
        let mut mark = |at| last = Some(last.map_or(at, |n: usize| n.max(at)));
        let t = trim_border(s);
        if t.starts_with(['p', 'e', 'r', 's', 't', 'c', 'a', '←', '→', '↑', '↓'])
            && affordance(t)
            && (raw.contains(['│', '┃', '║']) || context(&suffix(&lower[..offset], 2400)))
        {
            mark(offset)
        }
        if s.strip_prefix("do you trust the contents of this project?")
            .is_some_and(|t| t.is_empty() || t.trim() == "> yes, i trust this folder")
        {
            mark(start)
        }
        if provider == "cursor" && s.starts_with('│') && cursor_box(&lower[offset..]) {
            mark(start)
        }
        if provider == "codex" {
            if s.starts_with("would you like to run the following command?")
                || s.starts_with("would you like to apply the following changes?")
            {
                command = Some(start)
            }
            if let Some(i) = command
                && s.strip_prefix('›')
                    .and_then(|s| after_number(s.trim_start()))
                    .is_some_and(|s| s.starts_with(" yes, proceed"))
                && within(text, i, start, 2443)
            {
                mark(i)
            }
            if s.strip_prefix("codex needs ").is_some_and(|s| {
                s.strip_prefix("your ").unwrap_or(s).starts_with("approval")
                    || s.strip_prefix("your ")
                        .unwrap_or(s)
                        .starts_with("permission")
            }) {
                approval = Some(start)
            }
            if let Some(i) = approval
                && selected(s, '›').is_some_and(|s| s.starts_with("allow") || s.starts_with("yes"))
                && within(text, i, start, 1627)
            {
                mark(i)
            }
            if s.starts_with(['f', 'h', 'd', 'e', 'p']) {
                let tight = s.replace([' ', '\t'], "");
                if tight == "folderaccess" {
                    folder = Some(end)
                }
                if tight == "hooksneedreview" {
                    hooks = Some(end)
                }
                if tight.starts_with("doyoutrustthecontentsofthisdirectory?") {
                    directory = Some(end)
                }
                let pair = |prefix: &str, suffix: &str| {
                    tight
                        .strip_prefix(prefix)
                        .and_then(|t| t.strip_suffix(suffix))
                        .is_some_and(|s| units(s) <= 40)
                };
                if (folder.is_some_and(|i| within(text, i, start, 1600))
                    && ["escquit", "escback", "esccancel"]
                        .iter()
                        .any(|suffix| pair("entercontinue", suffix)))
                    || (hooks.is_some_and(|i| within(text, i, start, 1200))
                        && (pair("enterconfirm", "escskip")
                            || tight == "pressentertoconfirmoresctogoback"))
                    || (directory.is_some_and(|i| within(text, i, start, 1600))
                        && tight == "pressentertocontinue")
                {
                    mark(end - 1)
                }
            }
        }
        if provider == "claude" {
            if s.starts_with("claude needs your permission") {
                approval = Some(start)
            }
            if s.starts_with("do you want to proceed?") {
                proceed = Some(start)
            }
            if let Some(t) = selected(s, '❯') {
                let t = after_number(t)
                    .and_then(|v| v.strip_prefix(' '))
                    .unwrap_or(t);
                if let Some(i) = approval
                    && (t.starts_with("yes") || t.starts_with("allow"))
                    && within(text, i, start, 2430)
                {
                    mark(i)
                }
                if let Some(i) = proceed
                    && s.starts_with('❯')
                    && starts_word(t, "yes")
                    && within(text, i, start, 1623)
                {
                    mark(i)
                }
            }
            if s.starts_with('q')
                && s.split_whitespace().collect::<String>()
                    == "quicksafetycheck:isthisaprojectyoucreatedoroneyoutrust?"
            {
                mark(start)
            }
        }
    }
    last
}
pub fn blocked_prompt_index_in_tail(provider: &str, text: &str) -> i64 {
    blocked_byte(provider, text).map_or(-1, |at| units(&text[..at]) as i64)
}
