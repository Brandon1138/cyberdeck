use super::*;
use serde::Serialize;

pub const TAIL_BYTES: usize = 4000;
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SessionFatalError {
    pub reason: &'static str,
    pub detail: String,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ProviderLimitTermination {
    pub kind: &'static str,
    pub reason: &'static str,
    pub detail: String,
}
fn provider_lines<'a>(tail: &'a BoundedReplayTail<'_>) -> impl Iterator<Item = (usize, &'a str)> {
    let mut at = 0;
    tail.text.split('\n').enumerate().filter_map(move |(i, s)| {
        let start = at;
        at += s.len() + 1;
        if i == 0 && tail.truncated
            || s.is_empty()
            || s.starts_with(|c: char| {
                c.is_whitespace() || ">›❯⏺●○∙•·◆◇⎿⏵⎯│┃┆┊║▌▏▕╭╮╰╯┌┐└┘├┤┬┴┼─═━┈#*+-|/\\".contains(c)
            })
        {
            return None;
        }
        Some((start, s))
    })
}
fn retry(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    contains_word(&s, "retrying")
        || ["retry in ", "attempt "].iter().any(|marker| {
            s.match_indices(marker).any(|(i, _)| {
                let rest = &s[i + marker.len()..];
                !s[..i].ends_with(word)
                    && rest.starts_with(|c: char| c.is_ascii_digit())
                    && (*marker == "retry in "
                        || rest
                            .trim_start_matches(|c: char| c.is_ascii_digit())
                            .strip_prefix(" of ")
                            .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit())))
            })
        })
}
fn detail(s: &str) -> String {
    let s = collapse(s);
    if units(&s) > 240 {
        crate::jsjson::utf16_slice(&s, 0, Some(237)) + "..."
    } else {
        s
    }
}
fn fault(s: &str) -> Option<&'static str> {
    if !s.starts_with(['a', 'A', 's', 'S', 'f', 'F']) {
        return None;
    }
    let s = s.to_ascii_lowercase();
    if let Some(after) = s.strip_prefix("api error") {
        let after = after.strip_prefix(':').unwrap_or(after).trim_start();
        if after.starts_with('4')
            && after.get(..3).is_some_and(digits)
            && !after[3..].starts_with(word)
        {
            return Some(if contains_word(after, "authentication_error") {
                "provider authentication failed"
            } else if contains_word(after, "permission_error") {
                "provider denied the request"
            } else {
                "provider API rejected the request"
            });
        }
    }
    if (s.starts_with("stream error:") || s.starts_with("session error:"))
        && (s.contains("fatal") || s.contains("unrecoverable"))
    {
        return Some("provider stream failed");
    }
    if (s.starts_with("fatal: ") || s.starts_with("fatal error: ")) && s.contains("session") {
        return Some("provider session failed");
    }
    None
}
fn limit(s: &str) -> Option<(&'static str, &'static str)> {
    let lower = s.to_ascii_lowercase();
    if lower.contains("context") || lower.contains("prompt") {
        let s = lower.replace('\x60', "");
        if [
            "prompt is too long",
            "input length and max_tokens exceed context limit",
            "context window exceeded",
            "context length exceeded",
            "exceed the context window",
            "exceed the context length",
            "exceeds the context window",
            "exceeds the context length",
            "exceed the maximum context window",
            "exceed the maximum context length",
            "exceeds the maximum context window",
            "exceeds the maximum context length",
        ]
        .iter()
        .any(|p| contains_word(&s, p))
        {
            return Some((
                "prompt-too-long",
                "provider refused the prompt as too long for its context window",
            ));
        }
    }
    if !lower.contains("limit") {
        return None;
    }
    let s = lower.replace(['\'', '’'], "");
    if [
        "usage limit reached",
        "limit reset at",
        "limit resets at",
        "limit will reset at",
        "limit will resets at",
        "youve reached your session limit",
        "youve reached your weekly limit",
        "youve reached your usage limit",
        "youve hit your usage limit",
        "youve hit your weekly limit",
        "youve hit your session limit",
    ]
    .iter()
    .any(|p| contains_word(&s, p))
        || s.match_indices("-hour limit reached").any(|(i, phrase)| {
            let before = s[..i].trim_end_matches(|c: char| c.is_ascii_digit());
            before.len() < i && !before.ends_with(word) && !s[i + phrase.len()..].starts_with(word)
        })
    {
        return Some(("session-limit", "provider usage limit reached"));
    }
    None
}
pub fn detect_session_fatal_error_in_tail(
    tail: &BoundedReplayTail<'_>,
) -> Option<SessionFatalError> {
    let (i, line, reason) = provider_lines(tail)
        .filter_map(|(i, line)| Some((i, line, fault(line)?)))
        .last()?;
    (!retry(&tail.text[i..])).then(|| SessionFatalError {
        reason,
        detail: detail(line),
    })
}
pub fn detect_provider_limit_termination_in_tail(
    tail: &BoundedReplayTail<'_>,
) -> Option<ProviderLimitTermination> {
    let (i, line, (kind, reason)) = provider_lines(tail)
        .filter_map(|(i, line)| Some((i, line, limit(line)?)))
        .last()?;
    (!retry(&tail.text[i..])).then(|| ProviderLimitTermination {
        kind,
        reason,
        detail: detail(line),
    })
}
fn stripped(replay: &str) -> BoundedReplayTail<'static> {
    let plain = strip_terminal_control(replay);
    BoundedReplayTail {
        text: std::borrow::Cow::Owned(suffix(&plain, TAIL_BYTES).into_owned()),
        truncated: units(&plain) > TAIL_BYTES,
    }
}
pub fn detect_session_fatal_error(replay: &str) -> Option<SessionFatalError> {
    detect_session_fatal_error_in_tail(&stripped(replay))
}
pub fn detect_provider_limit_termination(replay: &str) -> Option<ProviderLimitTermination> {
    detect_provider_limit_termination_in_tail(&stripped(replay))
}
pub fn fatal_termination(tail: &BoundedReplayTail<'_>, at: &str) -> Option<serde_json::Value> {
    if let Some(t) = detect_provider_limit_termination_in_tail(tail) {
        return Some(
            serde_json::json!({"kind":t.kind,"reason":t.reason,"detail":t.detail,"at":at}),
        );
    }
    detect_session_fatal_error_in_tail(tail).map(|t|serde_json::json!({"kind":"provider-fault","reason":t.reason,"detail":t.detail,"at":at}))
}
