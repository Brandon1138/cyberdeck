use super::super::{CyberdeckMcpLaunch, ProviderError, Result, pretty};
use crate::store::files;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub const MCP_IDENTIFIER: &str = "plugin-cyberdeck-cyberdeck";
pub struct HostPaths {
    pub root: PathBuf,
    pub plugin_directory: PathBuf,
    pub config_directory: PathBuf,
}
impl HostPaths {
    pub fn new(directory: &Path, id: &str) -> Result<Self> {
        if id.is_empty() || id.contains('/') || matches!(id, "." | "..") {
            return Err(ProviderError::new("Invalid Cursor session id"));
        }
        let root = directory.join(id);
        Ok(Self {
            plugin_directory: root.join("cursor-mcp/cyberdeck"),
            config_directory: root.join("cursor-mcp/config"),
            root,
        })
    }
}
pub(super) fn write(path: &Path, value: &Value) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(pretty(value)?.as_bytes())?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    files::close(file)?;
    Ok(())
}
fn launch_file(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        files::ensure_private_directory(parent)?;
    }
    write(path, value)
}

pub fn write_host(paths: &HostPaths, id: &str, mcp: &CyberdeckMcpLaunch) -> Result<()> {
    launch_file(
        &paths.plugin_directory.join(".cursor-plugin/plugin.json"),
        &json!({
            "name":"cyberdeck","version":"1.0.0","description":"Cyberdeck broker control plane for this session"
        }),
    )?;
    launch_file(
        &paths.plugin_directory.join(".mcp.json"),
        &json!({"mcpServers":{"cyberdeck":mcp.server(id)}}),
    )?;
    launch_file(
        &paths.config_directory.join("cli-config.json"),
        &json!({
            "version":1,"approvalMode":"allowlist","permissions":{"allow":[format!("Mcp({MCP_IDENTIFIER}:*)")],"deny":[]}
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
pub fn write_notice_hooks(
    paths: &HostPaths,
    id: &str,
    mcp: Option<&CyberdeckMcpLaunch>,
    state: Option<&str>,
) -> Result<()> {
    let path = paths.plugin_directory.join("hooks/hooks.json");
    let (Some(mcp), Some(state)) = (mcp, state) else {
        files::optional(fs::remove_file(path))?;
        return Ok(());
    };
    let cli = Path::new(&mcp.cli_path);
    let mut entry = cli
        .parent()
        .unwrap_or(Path::new(""))
        .join("cli/notice-hook-entry");
    if let Some(extension) = cli.extension() {
        entry.set_extension(extension);
    }
    let hooks = |event: &str| {
        let command = [
            &mcp.node_path,
            &*entry.to_string_lossy(),
            "--actor-session",
            id,
            "--state-directory",
            state,
            "--format",
            "cursor",
            "--event",
            event,
        ]
        .map(quote)
        .join(" ");
        json!([{"command":command,"timeout":2}])
    };
    launch_file(
        &path,
        &json!({"version":1,"hooks":{"postToolUse":hooks("postToolUse"),"postToolUseFailure":hooks("postToolUseFailure")}}),
    )
}
