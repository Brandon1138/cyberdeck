use super::*;
pub(super) fn windows_path(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic()) && s[1..].starts_with(":\\")
}
fn effort(s: &str) -> bool {
    let s = collapse(s).to_ascii_lowercase();
    matches!(
        s.strip_suffix(" edited").unwrap_or(&s),
        "low" | "medium" | "high" | "extra high" | "auto"
    )
}
fn decimal(s: &str) -> bool {
    s.split_once('.')
        .map_or_else(|| digits(s), |(a, b)| digits(a) && digits(b))
}
fn status(rows: &[&str]) -> bool {
    let Some(first) = rows.first() else {
        return false;
    };
    let mode = matches!(
        first.to_ascii_lowercase().as_str(),
        "plan (shift+tab to cycle)" | "ask (shift+tab to cycle)" | "agent (shift+tab to cycle)"
    ) || first.split_once(' ').is_some_and(|(n, s)| {
        digits(n) && matches!(s.to_ascii_lowercase().as_str(), "task" | "tasks")
    });
    let footer = &rows[usize::from(mode)..];
    let Some(model) = footer.first() else {
        return false;
    };
    let skip = 1 + usize::from(footer.get(1).is_some_and(|s| effort(s)));
    let [path, branch @ ..] = &footer[skip..] else {
        return false;
    };
    if !(path.starts_with('/') || path.starts_with("~/"))
        || !match branch {
            [] => true,
            [branch] => path.ends_with('·') && branch.chars().all(|c| word(c) || "./-".contains(c)),
            _ => false,
        }
    {
        return false;
    }
    let name = |s: &str| s.chars().all(|c| word(c) || " .()/-".contains(c));
    let model = model.to_ascii_lowercase();
    if mode
        && model.split_once(' ').is_some_and(|(m, rest)| {
            matches!(m, "claude" | "gpt" | "composer" | "grok" | "gemini")
                && !rest.is_empty()
                && name(rest)
        })
    {
        return true;
    }
    let m = model.strip_suffix(" run everything").unwrap_or(&model);
    let Some((prefix, rest)) = m.split_once('·') else {
        return false;
    };
    if !prefix.starts_with(word) || !name(prefix) {
        return false;
    }
    let Some((pct, extra)) = rest.trim().split_once('%') else {
        return false;
    };
    decimal(pct)
        && (extra.is_empty()
            || extra
                .trim()
                .strip_prefix('·')
                .and_then(|s| s.trim().split_once(' '))
                .is_some_and(|(n, what)| {
                    digits(n) && matches!(what, "file" | "files" | "file edited" | "files edited")
                }))
}
pub(super) fn composer<'a>(lines: &[&'a str]) -> Option<(&'a str, bool)> {
    let mut below = vec![];
    for s in lines
        .iter()
        .rev()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .take(7)
    {
        if let Some(body) = composer::prompt("cursor", s) {
            below.reverse();
            if !below.is_empty() && !status(&below) {
                return None;
            }
            if let Some(before) = body.get(..body.len().saturating_sub(14))
                && body[before.len()..].eq_ignore_ascii_case("ctrl+c to stop")
                && before
                    .chars()
                    .rev()
                    .take_while(|c| c.is_whitespace())
                    .count()
                    >= 2
            {
                return Some((before.trim_end(), true));
            }
            return Some((body, false));
        }
        if !s.chars().all(|c| "─━═".contains(c)) {
            below.push(s)
        }
    }
    None
}
pub(super) fn footer_start(lines: &[&str]) -> usize {
    let Some(end) = lines.iter().rposition(|s| !s.trim().is_empty()) else {
        return lines.len();
    };
    let path = lines[end].trim();
    if end == 0
        || !(path == "~" || path.starts_with("~/") || path.starts_with('/') || windows_path(path))
    {
        return lines.len();
    }
    let mut i = end - 1;
    if i > 0 && effort(lines[i].trim()) {
        i -= 1
    }
    let meter = lines[i].trim();
    if let Some((before, after)) = meter.split_once('·')
        && let Some((_, count)) = before.trim_end().rsplit_once(char::is_whitespace)
        && count
            .strip_suffix(['k', 'K', 'm', 'M'])
            .is_some_and(decimal)
        && after.trim_start().split_once('%').is_some_and(|(s, _)| {
            !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
    {
        return i;
    }
    lines.len()
}
pub(super) fn working(s: &str) -> bool {
    if composer::prompt("cursor", s).is_some_and(|t| {
        t.strip_prefix("add a follow-up")
            .is_some_and(|r| r.trim() == "ctrl+c to stop" && r.len() >= 16)
    }) {
        return true;
    }
    let after = s.trim_start_matches(braille);
    let count = s[..s.len() - after.len()].chars().count();
    let value = after.trim_start();
    let tokens = |s: &str| {
        s.strip_suffix(" tokens")
            .or_else(|| s.strip_suffix(" token"))
            .is_some_and(|n| {
                let n = n.strip_suffix(['k', 'm']).unwrap_or(n).trim_end();
                !n.is_empty()
                    && n.chars()
                        .all(|c| c.is_ascii_digit() || c == '.' || c == ',')
            })
    };
    if value != after
        && (count > 0 && value.strip_prefix("editing ").is_some_and(tokens)
            || count == 2
                && (value == "working" || value.strip_prefix("working ").is_some_and(tokens)))
    {
        return true;
    }
    if let Some(t) = s.strip_prefix("ctrl+c to stop") {
        return t.is_empty() || t.trim_start().starts_with(['·', ')']);
    }
    if count <= 1
        && let Some(t) = value.strip_prefix("composing")
    {
        let t = t
            .trim_end_matches("ctrl+c to stop")
            .split(['·', '('])
            .next()
            .unwrap_or("")
            .trim_end();
        return t.is_empty() || t.strip_prefix(' ').is_some_and(tokens);
    }
    false
}
