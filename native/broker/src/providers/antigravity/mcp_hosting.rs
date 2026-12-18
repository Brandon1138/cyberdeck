use super::super::{CyberdeckMcpLaunch, ProviderError, Result, pretty};
use crate::store::files;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub const MCP_PERMISSION: &str = "mcp(cyberdeck/*)";
const SESSION_START_TIMEOUT: u8 = 5;
const PRE_INVOCATION_TIMEOUT: u8 = 2;

pub struct HostPaths {
    pub root: PathBuf,
    pub host_directory: PathBuf,
    pub settings_path: PathBuf,
}

impl HostPaths {
    pub fn new(directory: &Path, id: &str) -> Result<Self> {
        if id.is_empty() || id.contains('/') || matches!(id, "." | "..") {
            return Err(ProviderError::new("Invalid Antigravity session id"));
        }
        let root = directory.join(id);
        Ok(Self {
            host_directory: root.join("antigravity-mcp/host"),
            settings_path: root.join("antigravity-mcp/settings.json"),
            root,
        })
    }
}

fn write_text(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        files::ensure_private_directory(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(body.as_bytes())?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    files::close(file)?;
    Ok(())
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    write_text(path, &pretty(value)?)
}

fn best_effort_canonicalize(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub fn write_host(
    paths: &HostPaths,
    session: &Value,
    id: &str,
    mcp: &CyberdeckMcpLaunch,
) -> Result<()> {
    let agents = paths.host_directory.join(".agents");
    write_json(
        &agents.join("mcp_config.json"),
        &json!({"mcpServers":{"cyberdeck":mcp.server(id)}}),
    )?;
    let rules_path = agents.join("rules/AGENTS.md");
    if let Some(instructions) = session["providerInstructions"].as_str() {
        write_text(&rules_path, &format!("{instructions}\n"))?;
    } else {
        files::optional(fs::remove_file(rules_path))?;
    }
    let cwd = session["cwd"].as_str().unwrap_or_default();
    let canonical_cwd = best_effort_canonicalize(Path::new(cwd));
    let canonical_host = best_effort_canonicalize(&paths.host_directory);
    let trusted = if canonical_cwd == canonical_host {
        vec![canonical_cwd]
    } else {
        vec![canonical_cwd, canonical_host]
    };
    write_json(
        &paths.settings_path,
        &json!({
            "trustedWorkspaces": trusted,
            "permissions": {
                "allow": [MCP_PERMISSION]
            }
        }),
    )
}

fn quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:@-".contains(&b))
    {
        arg.into()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

pub fn write_hooks(
    paths: &HostPaths,
    session: &Value,
    id: &str,
    mcp: Option<&CyberdeckMcpLaunch>,
    state: Option<&str>,
) -> Result<()> {
    let path = paths.host_directory.join(".agents/hooks.json");
    let (Some(mcp), Some(state)) = (mcp, state) else {
        files::optional(fs::remove_file(path))?;
        return Ok(());
    };
    if session["kind"].as_str().is_none() {
        files::optional(fs::remove_file(path))?;
        return Ok(());
    }
    let cli = Path::new(&mcp.cli_path);
    let mut entry = cli
        .parent()
        .unwrap_or(Path::new(""))
        .join("cli/notice-hook-entry");
    if let Some(extension) = cli.extension() {
        entry.set_extension(extension);
    }
    let entry_str = entry.to_string_lossy().into_owned();
    let command = |event: &str, bind_only: bool| {
        let mut parts = vec![
            mcp.node_path.as_str(),
            entry_str.as_str(),
            "--actor-session",
            id,
            "--state-directory",
            state,
            "--format",
            "antigravity",
            "--event",
            event,
        ];
        if bind_only {
            parts.push("--bind-only");
        }
        parts.into_iter().map(quote).collect::<Vec<_>>().join(" ")
    };
    let orchestrator = session["kind"] == "orchestrator";
    write_json(
        &path,
        &json!({
            "cyberdeck": {
                "SessionStart": [{
                    "type": "command",
                    "command": command("SessionStart", true),
                    "timeout": SESSION_START_TIMEOUT
                }],
                "PreInvocation": [{
                    "type": "command",
                    "command": command("PreInvocation", !orchestrator),
                    "timeout": PRE_INVOCATION_TIMEOUT
                }]
            }
        }),
    )
}

pub fn read_conversation_binding(state_directory: &str, session_id: &str) -> Option<Value> {
    if session_id.is_empty() || session_id.contains('/') || matches!(session_id, "." | "..") {
        return None;
    }
    let path = Path::new(state_directory)
        .join("threads/antigravity-conversations")
        .join(format!("{session_id}.json"));
    let body = fs::read_to_string(path).ok()?;
    let row = crate::jsjson::document(&body).ok()?;
    let valid = [
        "sessionId",
        "nativeSessionId",
        "transcriptPath",
        "cwd",
        "observedAt",
    ]
    .iter()
    .all(|k| row[*k].as_str().is_some_and(|s| !s.is_empty()));
    valid.then_some(row.into_value())
}
