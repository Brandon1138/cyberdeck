use bytes::Bytes;
pub fn submit_key(provider: &str) -> Bytes {
    if matches!(provider, "codex" | "claude") {
        Bytes::from_static(b"\x1b[13u")
    } else {
        Bytes::from_static(b"\r")
    }
}
pub fn encode_prompt(provider: &str, message: &str) -> Bytes {
    let text = crate::jsjson::node_utf8(message);
    match provider {
        "codex" if !text.starts_with("\x1b[200~") || !text.ends_with("\x1b[201~") => {
            Bytes::from(format!("\x1b[200~{text}\x1b[201~\x1b[13u"))
        }
        "codex" | "claude" => Bytes::from(format!("{text}\x1b[13u")),
        "grok" => {
            use base64::{Engine as _, engine::general_purpose::STANDARD};
            Bytes::from(format!("CD1 {}\r", STANDARD.encode(text.as_bytes())))
        }
        "antigravity" => Bytes::from(format!("{text}\r")),
        _ => Bytes::from(format!("{text}\n")),
    }
}
mod gates;
mod modal;
mod retirement;
use super::contract::{RegistryError, Task};
pub use gates::*;
pub use modal::*;
pub use retirement::*;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;

pub const WAKE_OPERATOR_QUIET_MS: u64 = 3_000;
pub const SUBMIT_VERIFY_MS: u64 = 1500;
pub const SUBMIT_VERIFY_MAX_PRESSES: u8 = 2;
pub const SUBMIT_VERIFY_MAX_CHECKS: u8 = 8;
pub const SUBMIT_VERIFY_HEAD_CHARS: isize = 48;

pub fn normalized_head(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::jsjson::utf16_slice(&collapsed, 0, Some(SUBMIT_VERIFY_HEAD_CHARS))
}
pub fn composer_holds_message(content: &str, head: &str, length: usize) -> bool {
    if head.is_empty() || content.is_empty() {
        return false;
    }
    let lower = content.to_ascii_lowercase();
    if ["[pasted content", "[pasted text"].iter().any(|s| {
        lower
            .strip_prefix(s)
            .is_some_and(|s| !s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
    }) {
        return length > 200;
    }
    content.starts_with(head) || head.starts_with(content)
}

/// The returned owned guard keeps broker admission in force through the write.
/// Drop it only when the protected operation has completed.
pub trait InstructionAdmission: Send + Sync {
    fn acquire(&self) -> Task<'_, Box<dyn Send>>;
    fn retry_held(&self, error: &RegistryError) -> bool {
        error.code == "WAKE_HELD"
    }
}

#[derive(Clone)]
pub struct Instruction {
    pub message: String,
    pub source: &'static str,
    pub metadata: Value,
    pub instruction_id: Option<String>,
    pub admission: Option<Arc<dyn InstructionAdmission>>,
}
impl Instruction {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: "orchestrator",
            metadata: serde_json::json!({}),
            instruction_id: None,
            admission: None,
        }
    }
    pub fn wake(&self, id: &str, record: &Value) -> bool {
        self.source == "broker"
            && self.metadata["brokerOwned"] == true
            && self.metadata["submissionKind"] == "wake"
            && self.metadata["actorSessionId"] == id
            && record["kind"] == "orchestrator"
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionDelivery {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_turn: Option<u64>,
    pub at: String,
}
impl InstructionDelivery {
    pub fn held(hold: &'static str) -> Self {
        Self {
            state: if hold == "worker-terminal" || delivery_hold_failed(hold) {
                "undelivered"
            } else {
                "queued"
            },
            hold: Some(hold),
            detail: Some(delivery_detail(hold)),
            expected_turn: None,
            at: super::timestamp(),
        }
    }
}
pub fn refused() -> RegistryError {
    let mut e = RegistryError::new("SESSION_BUSY", delivery_detail("human-controller"));
    e.instruction_refused = true;
    e
}
#[cfg(test)]
mod tests;
