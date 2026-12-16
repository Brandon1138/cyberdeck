use super::{
    noise::{line_noise_reason, spinner, undecorate},
    *,
};
use crate::jsjson;
use serde_json::json;

pub const PREVIEW_STORAGE_LIMIT: usize = 600;
pub const PREVIEW_MESSAGE_WINDOW: usize = 40;
pub const NO_PREVIEW_TEXT: &str = "No response yet";

pub fn conversation_preview(input: &Value) -> Value {
    let max = input
        .get("maxLength")
        .map_or(PREVIEW_STORAGE_LIMIT, |n| index(n) as usize);
    let result = |s: &str, kind: &str, source: &str| json!({"text":truncate_preview(s,max),"kind":kind,"source":source});
    let messages = list(&input["transcript"]);
    let latest = |role: &str| {
        messages
            .iter()
            .rev()
            .filter(|m| m["role"] == role)
            .map(|m| extract_prose(text(&m["text"]), false))
            .find(|s| !s.is_empty())
    };
    if let Some(s) = latest("assistant") {
        return result(&s, "assistant", "transcript");
    }
    let stored = extract_prose(text(&input["storedPreview"]), false);
    if !stored.is_empty() {
        return result(&stored, "assistant", "record");
    }
    let plain = plain_terminal_text(text(&input["replay"]));
    let mut prompt = String::new();
    let mut response = plain.as_str();
    for (i, line) in plain
        .rmatch_indices('\n')
        .map(|(i, _)| (i + 1, &plain[i + 1..]))
        .chain(std::iter::once((0, plain.as_str())))
    {
        let row = line.split('\n').next().unwrap_or_default();
        let normalized = normalize(row);
        if line_noise_reason(&normalized, true) == Some("prompt-echo") {
            if response.len() == plain.len() {
                response = plain.get(i + row.len() + 1..).unwrap_or_default();
            }
            prompt = strip_markdown(
                normalized
                    .strip_prefix(['›', '❯', '»', '>'])
                    .unwrap_or(&normalized)
                    .trim_start(),
            );
            if !prompt.is_empty() {
                break;
            }
        }
    }
    let prose = extract_prose(response, true);
    if !prose.is_empty() {
        return result(&prose, "assistant", "terminal");
    }
    let task = extract_prose(text(&input["prompt"]), false);
    let fallback = if !task.is_empty() {
        task
    } else {
        latest("user").unwrap_or(prompt)
    };
    if !fallback.is_empty() {
        return result(&fallback, "prompt", "prompt");
    }
    json!({"text":NO_PREVIEW_TEXT,"kind":"none","source":"none"})
}

pub fn truncate_preview(s: &str, max: usize) -> String {
    // JS spread counts Unicode scalars, lastIndexOf counts UTF-16 units.
    let mut units = Vec::new();
    for (i, scalar) in char::decode_utf16(jsjson::utf16_units(s)).enumerate() {
        if i == max {
            break;
        }
        match scalar {
            Ok(c) => units.extend_from_slice(c.encode_utf16(&mut [0; 2])),
            Err(e) => units.push(e.unpaired_surrogate()),
        }
    }
    if units.len() == jsjson::utf16_len(s) || max <= 1 {
        return jsjson::from_utf16(units);
    }
    let limit = max - 1;
    units.pop();
    if matches!(units.last(), Some(0xd800..=0xdbff))
        && jsjson::utf16_units(s)
            .nth(units.len())
            .is_some_and(|u| (0xdc00..=0xdfff).contains(&u))
    {
        units.pop();
    }
    if let Some(i) = units.iter().rposition(|u| *u == 32)
        && i >= limit / 2
    {
        units.truncate(i);
    }
    let head = jsjson::from_utf16(units);
    let head = head.trim_end_matches(|c| space(c) || ",;:·–—-".contains(c));
    format!(
        "{}…",
        head.strip_suffix('…')
            .or_else(|| head.strip_suffix("..."))
            .unwrap_or(head)
    )
}

fn normalize(line: &str) -> String {
    line.split(space)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn fragment(s: &str) -> bool {
    if s.starts_with('…') || s.starts_with("...") {
        return true;
    }
    if jsjson::utf16_len(s) >= 16
        && s.split(space).any(|word| {
            let mut chars = word.chars();
            chars.next().is_some_and(char::is_alphabetic)
                && chars.next().is_none()
                && !matches!(word, "a" | "A" | "I")
        })
    {
        return true;
    }
    let bare = undecorate(s)
        .trim_start_matches(|c| spinner(c) || matches!(c, '·' | '•'))
        .trim_start_matches(space);
    bare.split_whitespace().count() < 4
        && !bare.ends_with(['.', '!', '?'])
        && bare
            .chars()
            .filter(|c| c.is_alphanumeric())
            .map(char::len_utf16)
            .sum::<usize>()
            < 12
}

fn sentence(s: &str) -> bool {
    !s.starts_with('…')
        && !s.starts_with("...")
        && strip_markdown(s)
            .chars()
            .find(|c| c.is_alphanumeric())
            .is_some_and(|c| c.is_numeric() || c.to_uppercase().eq([c]))
}

pub fn extract_prose(raw: &str, terminal: bool) -> String {
    let mut fenced = false;
    let mut kept = Vec::new();
    let mut fragments = Vec::new();
    let mut adjacent = false;
    for row in raw.split('\n') {
        let line = normalize(row);
        let fence = line.starts_with("~~~") || line.starts_with("\x60\x60\x60");
        if fence || fenced || !line.is_empty() && line_noise_reason(&line, terminal).is_some() {
            if fence {
                fenced = !fenced;
            }
            fragments.clear();
            adjacent = true;
        } else if !line.is_empty() && (row.starts_with("    ") || fragment(&line)) {
            if !adjacent {
                fragments.push(line);
            }
        } else {
            adjacent = false;
            kept.append(&mut fragments);
            if !line.is_empty() {
                kept.push(line);
            }
        }
    }
    kept.append(&mut fragments);
    let start = kept.iter().position(|s| sentence(s));
    if start.is_none()
        && let Some(s) = kept.first_mut()
    {
        let recovered = s
            .match_indices(['.', '!', '?'])
            .filter_map(|(i, _)| s[i + 1..].strip_prefix(' '))
            .find(|r| r.starts_with(char::is_uppercase));
        *s = recovered
            .or_else(|| s.strip_prefix('…'))
            .or_else(|| s.strip_prefix("..."))
            .unwrap_or(s)
            .trim_start()
            .to_owned();
    }
    kept[start.unwrap_or_default()..]
        .iter()
        .map(|line| strip_markdown(undecorate(line)))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn links(mut s: &str, open: &str) -> String {
    let mut out = String::new();
    while let Some(i) = s.find(open) {
        out.push_str(&s[..i]);
        s = &s[i + open.len()..];
        if let Some((label, rest)) = s.split_once(']')
            && let Some(rest) = rest.strip_prefix('(')
            && let Some((_, tail)) = rest.split_once(')')
        {
            out.push_str(label);
            s = tail;
        } else {
            out.push_str(open);
        }
    }
    out + s
}

fn emphasis(mut s: &str, marker: &str, single: bool) -> String {
    let mut out = String::new();
    let tick = marker == "\x60";
    let delim = marker.as_bytes()[0] as char;
    let blocked = |c: char| c == delim || c.is_alphanumeric();
    while let Some(i) = s.find(marker) {
        let mut width = marker.len();
        if tick {
            width = s[i..].bytes().take(3).take_while(|b| *b == 96).count();
        }
        let rest = &s[i + width..];
        out.push_str(&s[..i]);
        if !(single && s[..i].ends_with(blocked))
            && let Some(j) = rest.find(delim)
            && j > 0
            && rest[j..].starts_with(marker)
        {
            let close = if tick {
                rest[j..].bytes().take(3).take_while(|b| *b == 96).count()
            } else {
                marker.len()
            };
            if !(single && rest[j + close..].starts_with(blocked)) {
                out.push_str(&rest[..j]);
                s = &rest[j + close..];
                continue;
            }
        }
        out.push(delim);
        s = &s[i + 1..];
    }
    out + s
}

pub fn strip_markdown(s: &str) -> String {
    let mut s = s.trim_start_matches(space);
    let head = s.trim_start_matches('#');
    if (1..=6).contains(&(s.len() - head.len())) && head.starts_with(space) {
        s = head.trim_start_matches(space);
    }
    if let Some(rest) = s.strip_prefix('>') {
        s = rest.trim_start_matches(space);
    }
    let after = s.trim_start_matches(|c: char| c.is_ascii_digit());
    if let Some(tail) = s.strip_prefix(['-', '*', '+', '•']).or_else(|| {
        (after.len() < s.len())
            .then(|| after.strip_prefix(['.', ')']))
            .flatten()
    }) && tail.starts_with(space)
    {
        s = tail.trim_start_matches(space);
    }
    let mut result = links(&links(s, "!["), "[");
    for marker in ["\x60", "**", "__", "*", "_", "~~"] {
        if result.contains(marker) {
            result = emphasis(&result, marker, matches!(marker, "*" | "_"));
        }
    }
    let mut s = result.as_str();
    let mut plain = String::new();
    while let Some((head, tail)) = s.split_once('<') {
        plain.push_str(head);
        if tail
            .strip_prefix('/')
            .unwrap_or(tail)
            .starts_with(|c: char| c.is_ascii_alphabetic())
            && let Some((_, rest)) = tail.split_once('>')
        {
            s = rest;
        } else {
            plain.push('<');
            s = tail;
        }
    }
    plain.push_str(s);
    normalize(&plain.replace('|', " "))
}

// P2-MERGE(rt-spine): use plain_terminal_text once available.
fn plain_terminal_text(raw: &str) -> String {
    let mut s = raw;
    let mut out = String::new();
    while let Some((head, tail)) = s.split_once('\x1b') {
        out.push_str(head);
        s = tail;
        if let Some(body) = tail.strip_prefix(']') {
            if let Some(end) = body
                .find('\x07')
                .map(|i| i + 1)
                .into_iter()
                .chain(body.find("\x1b\\").map(|i| i + 2))
                .min()
            {
                s = &body[end..];
                continue;
            }
        } else if let Some(body) = tail.strip_prefix('[') {
            let rest = body
                .trim_start_matches(|c| ('0'..='?').contains(&c))
                .trim_start_matches(|c| (' '..='/').contains(&c));
            if rest.starts_with(|c| ('@'..='~').contains(&c)) {
                if rest.starts_with(['C', 'G'])
                    && body[..body.len() - rest.len()]
                        .bytes()
                        .all(|b| b.is_ascii_digit())
                {
                    out.push(' ');
                }
                s = &rest[1..];
                continue;
            }
        } else if tail.starts_with(['(', ')'])
            && matches!(tail.as_bytes().get(1), Some(b'0'..=b'9' | b'A'..=b'Z'))
        {
            s = &tail[2..];
            continue;
        }
        if tail.starts_with(|c| ('@'..='_').contains(&c)) {
            s = &tail[1..];
        }
    }
    out.push_str(s);
    out = out.replace("\r\n", "\n").replace('\r', "\n");
    out.retain(|c| !matches!(c,'\0'..='\x08'|'\x0b'..='\x1f'|'\x7f'));
    out
}
