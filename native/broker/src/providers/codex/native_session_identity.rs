use crate::jsjson;
use indexmap::IndexSet;

pub fn codex_session_marker(actor: &str) -> String {
    format!("[cyberdeck-native-session:{actor}]")
}

pub fn codex_developer_instructions(actor: &str, instructions: Option<&str>) -> String {
    let marker = codex_session_marker(actor);
    match instructions {
        Some(text) if text.lines().any(|line| line == marker) => text.into(),
        Some(text) => format!("{text}\n\n{marker}"),
        None => marker,
    }
}

pub fn codex_session_claims(line: &str) -> Vec<String> {
    let Ok(frame) = jsjson::document(line) else {
        return vec![];
    };
    let p = &frame["payload"];
    let mut claims = IndexSet::new();
    let mut inspect = |text: &str| {
        const PREFIX: &str = "[cyberdeck-native-session:";
        for line in text.split(['\n', '\r', '\u{2028}', '\u{2029}']) {
            if let Some(prefix) = line.get(..PREFIX.len())
                && prefix.eq_ignore_ascii_case(PREFIX)
                && let Some(id) = line[PREFIX.len()..].strip_suffix(']')
                && id.len() == 36
                && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            {
                claims.insert(id.to_owned());
            }
        }
    };
    if frame["type"] == "turn_context" {
        if let Some(text) = p["developer_instructions"].as_str() {
            inspect(text);
        }
    } else if frame["type"] == "response_item"
        && p["type"] == "message"
        && p["role"] == "developer"
        && let Some(blocks) = p["content"].as_array()
    {
        for block in blocks {
            if block["type"] == "input_text"
                && let Some(text) = block["text"].as_str()
            {
                inspect(text);
            }
        }
    }
    claims.into_iter().collect()
}

// The native paste-burst heuristic swallows an unframed Enter. Idempotent
// framing also accepts the body already supplied by a container executor.
pub const SUBMIT_KEY: &[u8] = b"\x1b[13u";
pub fn submit_input(text: &str) -> Vec<u8> {
    let mut result = Vec::with_capacity(text.len() + 17);
    let framed = text.starts_with("\x1b[200~") && text.ends_with("\x1b[201~");
    if !framed {
        result.extend_from_slice(b"\x1b[200~");
    }
    result.extend_from_slice(jsjson::node_utf8(text).as_bytes());
    if !framed {
        result.extend_from_slice(b"\x1b[201~");
    }
    result.extend_from_slice(SUBMIT_KEY);
    result
}
/// Called after resolving inherited settings. Protect the prompt after "--"
/// and the native id at the end of a resume from option scanning/insertion.
pub fn apply_override(
    args: &mut Vec<String>,
    actor: &str,
    inherited: Option<&str>,
) -> super::Result<()> {
    let value = codex_developer_instructions(actor, inherited);
    let setting = format!(
        "developer_instructions={}",
        jsjson::stringify(&value.into())?
    );
    let end = args.iter().position(|v| v == "--").unwrap_or(args.len());
    if let Some(i) = args[..end].windows(2).position(|w| {
        matches!(w[0].as_str(), "-c" | "--config") && w[1].starts_with("developer_instructions=")
    }) {
        args[i + 1] = setting;
    } else {
        let at = if end == args.len() && args.first().is_some_and(|s| s == "resume") {
            end - 1
        } else {
            end
        };
        args.splice(at..at, ["-c".into(), setting]);
    }
    Ok(())
}
