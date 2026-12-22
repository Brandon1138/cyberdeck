use super::super::contract::Result;
use bytes::Bytes;
use serde_json::{Value, json};

/// No untrusted answer bytes are ever used to construct an input frame.
pub fn modal_answer_key_sequence(provider: &str, kind: &str, id: &str) -> Option<Bytes> {
    let s: &'static [u8] = match (provider, kind, id) {
        ("cursor", "workspace-trust", "trust") | ("cursor", "mcp-approval", "approve") => b"a",
        ("cursor", "workspace-trust" | "mcp-approval", "dismiss") => b"\x1b",
        ("claude", "workspace-trust", "trust") | ("claude", "plan-confirm", "proceed-manual") => {
            b"2"
        }
        ("claude", "workspace-trust", "exit" | "continue-without-permissions")
        | ("claude", "plan-confirm", "proceed-auto")
        | ("claude", "permission-approval", "approve") => b"1",
        ("claude", "plan-confirm", "keep-planning") => b"3",
        ("claude", "permission-approval", "deny") => b"\x1b",
        ("codex", "workspace-trust", "trust") => b"k\r",
        ("codex", "workspace-trust", "decline" | "ask-every-time") => b"2",
        ("codex", "hook-review", "continue-without-hooks") => b"3",
        ("codex", "mcp-approval" | "permission-approval", "approve") => b"\r",
        ("codex", "mcp-approval" | "permission-approval", "deny") => b"\x1b",
        ("grok", "permission-approval" | "mcp-approval", "approve") => b"1\r",
        ("grok", "permission-approval" | "mcp-approval", "deny") => b"2\r",
        ("antigravity", "permission-approval", "approve") => b"\r",
        ("antigravity", "permission-approval", "deny") => b"\x1b[B\r",
        ("antigravity", "workspace-trust", "trust") => b"1",
        ("antigravity", "workspace-trust", "dismiss") => b"\x1b",
        _ => return None,
    };
    Some(Bytes::from_static(s))
}
pub fn answer_worker_modal(
    provider: &str,
    descriptor: Option<&Value>,
    fingerprint: &str,
    answer: &str,
    press: impl FnOnce(Bytes) -> Result<()>,
) -> Result<Value> {
    let Some(d) = descriptor else {
        return Ok(json!({"status":"no-modal"}));
    };
    let refuse = |status: &str| Ok(json!({"status":status,"descriptor":d}));
    let answers = d["answers"].as_array().map_or(&[][..], Vec::as_slice);
    if d["kind"] == "unknown" || answers.is_empty() {
        return refuse("unrecognized");
    }
    if d["fingerprint"] != fingerprint {
        return refuse("fingerprint-mismatch");
    }
    let Some(choice) = answers.iter().find(|a| a["id"] == answer) else {
        return refuse("unsupported-answer");
    };
    let Some(keys) =
        modal_answer_key_sequence(provider, d["kind"].as_str().unwrap_or_default(), answer)
    else {
        return refuse("unsupported-answer");
    };
    press(keys)?;
    Ok(json!({"status":"pressed","descriptor":d,"answer":choice}))
}
