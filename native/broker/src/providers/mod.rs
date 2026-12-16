//! Provider ports for validated TS-shaped session records. Build before any
//! side effects, then prepare and materialize on the runtime's blocking pool.
//! Spawn with env_clear() and only the plan's environment.
pub mod claude;
pub mod codex_adapter;
pub mod commands;
pub mod environment;
pub mod files;
pub mod hooks;
pub mod images;
pub mod models;
mod permissions;
mod resume;
#[cfg(test)]
mod tests;
pub mod worker;

// rt-prov-b subtrees (codex/, cursor/, antigravity/) and their shared helpers.
#[path = "ext.rs"]
mod ext;
pub use ext::*;

pub use crate::store::Result;
use crate::{jsjson, store::StoreError};
pub use environment::Environment;
pub use files::{LaunchFile, SessionLaunchFiles};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderLaunchSpec {
    pub executable: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Environment,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<Terminal>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sensitive_arg_indexes: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Terminal {
    Pty,
    Pipe,
}

#[derive(Clone)]
pub struct CyberdeckMcpLaunch {
    pub node_path: String,
    pub cli_path: String,
}

pub struct LaunchPlan {
    pub spec: ProviderLaunchSpec,
    pub files: Vec<LaunchFile>,
}
impl LaunchPlan {
    pub fn write_files(&self) -> Result<()> {
        for file in &self.files {
            file.write()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum Launch<'a> {
    Start(Option<&'a str>),
    Resume,
}

// P2-MERGE(rt-spine): reconcile with runtime::contract::ProviderSessionAdapter.
// Codex sets codexActorMarker on the record. Persist only the prepared spec.
pub trait ProviderSessionAdapter: Send + Sync {
    fn id(&self) -> &'static str;
    fn build_spec(&self, session: &mut Value, mode: Launch<'_>) -> Result<ProviderLaunchSpec>;
    fn prepare_launch(
        &self,
        session: &mut Value,
        spec: &mut ProviderLaunchSpec,
    ) -> Result<Vec<LaunchFile>>;
    fn plan(&self, session: &mut Value, mode: Launch<'_>) -> Result<LaunchPlan> {
        let mut spec = self.build_spec(session, mode)?;
        let files = self.prepare_launch(session, &mut spec)?;
        Ok(LaunchPlan { spec, files })
    }
    fn cleanup_launch(&self, _session: &Value) -> Result<()> {
        Ok(())
    }
    fn submit_key(&self) -> &'static [u8] {
        b"\r"
    }
    fn submit_input(&self, message: &str) -> Vec<u8> {
        let mut bytes = jsjson::node_utf8(message).into_owned().into_bytes();
        bytes.extend(self.submit_key());
        bytes
    }
}

/// Supplied only by the broker policy boundary. An omitted callback means
/// the native dialog is left alone. No launch adapter infers authorization.
pub type WorkspaceTrust = dyn Fn(&str) -> Result<()> + Send + Sync;

pub fn resolved_launch_record(
    spec: &ProviderLaunchSpec,
    mode: Launch<'_>,
    resolved_at: &str,
) -> Value {
    let mut truncated = spec.args.len() > 256;
    let mut bound = |text: &str| {
        if jsjson::utf16_len(text) <= 4096 {
            text.to_owned()
        } else {
            truncated = true;
            jsjson::utf16_slice(text, 0, Some(4096))
        }
    };
    let args: Vec<_> = spec
        .args
        .iter()
        .take(256)
        .enumerate()
        .map(|(i, arg)| {
            if spec.sensitive_arg_indexes.contains(&i) {
                "[REDACTED_PROVIDER_PROMPT]".into()
            } else {
                bound(arg)
            }
        })
        .collect();
    let mut cyberdeck = json!({});
    let mut count = 0;
    for (key, value) in &spec.env {
        match key.as_str() {
            "CYBERDECK_PROCESS_ROLE"
            | "CYBERDECK_WORKER_MODE"
            | "DISABLE_UPDATES"
            | "ENABLE_TOOL_SEARCH"
            | "CYBERDECK_SCOUT_DROP_BOX"
            | "CYBERDECK_SCOUT_REPORT_PATH" => {
                cyberdeck[key] = jsjson::utf16_slice(value, 0, Some(256)).into()
            }
            _ => count += 1,
        }
    }
    let executable = bound(&spec.executable);
    let cwd = bound(&spec.cwd);
    json!({
        "mode": if matches!(mode, Launch::Resume) { "resume" } else { "launch" },
        "transport": spec.transport.unwrap_or(Terminal::Pty), "resolvedAt": resolved_at,
        "executable": executable, "args": args, "cwd": cwd,
        "cyberdeckEnv": cyberdeck, "inheritedEnvCount": count, "truncated": truncated
    })
}

pub fn error(code: &'static str, message: impl Into<String>) -> StoreError {
    StoreError::Diagnostic {
        code,
        message: message.into(),
        line: None,
    }
}
pub fn resume_unavailable(provider: &str) -> StoreError {
    error(
        "SESSION_RESUME_UNAVAILABLE",
        format!("{provider} conversation resume is not yet verified for Cyberdeck sessions"),
    )
}
pub fn unsupported_effort(provider: &str) -> StoreError {
    error(
        "PROVIDER_EFFORT_UNSUPPORTED",
        format!("{provider} does not expose a verified reasoning-effort option"),
    )
}
pub fn unsupported_approval(provider: &str) -> StoreError {
    error(
        "APPROVAL_MODE_NOT_SUPPORTED",
        format!("{provider} does not support Cyberdeck approval mode auto"),
    )
}
pub fn permission_not_applied(message: impl Into<String>) -> StoreError {
    error("PROVIDER_PERMISSION_MODE_NOT_APPLIED", message)
}
pub fn read_only_canary_failed(message: impl Into<String>) -> StoreError {
    error("PROVIDER_READ_ONLY_CANARY_FAILED", message)
}
pub fn mcp_isolation_failed(message: impl Into<String>) -> StoreError {
    error("PROVIDER_MCP_ISOLATION_FAILED", message)
}

fn required<'a>(session: &'a Value, field: &'static str) -> Result<&'a str> {
    session[field].as_str().ok_or(StoreError::Invalid(field))
}
fn whitespace(c: char) -> bool {
    c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace())
}
fn trim(s: &str) -> &str {
    s.trim_matches(whitespace)
}
fn extend(args: &mut Vec<String>, values: &[&str]) {
    args.extend(values.iter().map(|v| (*v).to_owned()));
}
