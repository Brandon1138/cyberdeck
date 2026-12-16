use super::super::{LaunchSpec, ProviderError, Result, blocking, field};
use super::mcp_hosting;
use crate::{jsjson, store::files};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

pub(super) const SCRATCH: [(&str, &str); 4] = [
    ("CURSOR_CONFIG_DIR", "cursor-config"),
    ("CURSOR_DATA_DIR", "cursor-data"),
    ("NODE_COMPILE_CACHE", "node-cache"),
    ("TMPDIR", "tmp"),
];
const ANCHOR: &str = "__cyberdeck_scout_isolation__";

async fn read_pipe(pipe: impl AsyncRead + Unpin, limit: usize, stream: &str) -> Result<Vec<u8>> {
    let mut out = vec![];
    pipe.take(limit as u64 + 1).read_to_end(&mut out).await?;
    if out.len() > limit {
        return Err(ProviderError::new(format!(
            "{stream} maxBuffer length exceeded"
        )));
    }
    Ok(out)
}
pub(super) async fn bounded_command(mut command: Command, limit: usize) -> Result<String> {
    let display = command.as_std().get_program().to_string_lossy().to_string();
    let args = command
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ProviderError::new(format!("spawn {display} ENOENT"))
            } else {
                e.into()
            }
        })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ProviderError::new("Missing stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ProviderError::new("Missing stderr"))?;
    let (out, err, status) = tokio::try_join!(
        read_pipe(stdout, limit, "stdout"),
        read_pipe(stderr, limit, "stderr"),
        async { Ok(child.wait().await?) }
    )?;
    if !status.success() {
        return Err(ProviderError::new(format!(
            "Command failed: {display} {args}\n{}",
            String::from_utf8_lossy(&err)
        )));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

pub async fn isolate_scout_mcp(s: &Value, spec: &LaunchSpec) -> Result<()> {
    if s["profile"] != "scout" || s.get("scout").is_none() {
        return Ok(());
    }
    isolate(s, spec).await.map_err(|e| {
        ProviderError::coded(
            "PROVIDER_MCP_ISOLATION_FAILED",
            format!("Scout could not disable Cursor MCP tools: {e}"),
        )
    })
}
async fn isolate(s: &Value, spec: &LaunchSpec) -> Result<()> {
    let home = spec
        .env
        .get("HOME")
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .ok_or_else(|| ProviderError::new("Missing home directory"))?;
    let cwd = PathBuf::from(field(s, "cwd")?);
    let root = PathBuf::from(field(&s["scout"], "dropBoxPath")?);
    let data = root.join("cursor-data");
    let ids = blocking(move || {
        let mut ids = vec![ANCHOR.to_string()];
        for dir in [home, cwd] {
            let path = dir.join(".cursor/mcp.json");
            let Some(bytes) = files::optional(fs::read(&path))
                .map_err(|e| ProviderError::io_at(e, "open", &path))?
            else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let config = jsjson::document(&text)
                .map_err(|e| ProviderError::new(jsjson::syntax_message(&text, &e)))?;
            if config.is_null() {
                return Err(ProviderError::new(
                    "Cannot read properties of null (reading 'mcpServers')",
                ));
            }
            let servers = config["mcpServers"].as_object().ok_or_else(|| {
                ProviderError::new(format!("Invalid MCP configuration at {}", path.display()))
            })?;
            ids.extend(servers.keys().cloned());
        }
        ids.sort_by(|a, b| jsjson::utf16_units(a).cmp(jsjson::utf16_units(b)));
        ids.dedup();
        for (_, dir) in SCRATCH {
            files::ensure_private_directory(&root.join(dir))?;
        }
        Ok(ids)
    })
    .await?;
    let mut command = spec.command();
    command
        .current_dir(field(s, "cwd")?)
        .args(["mcp", "disable", ANCHOR]);
    tokio::time::timeout(Duration::from_secs(8), bounded_command(command, 256 * 1024))
        .await
        .map_err(|_| {
            ProviderError::new(format!(
                "Command failed: {} mcp disable {ANCHOR}\n",
                spec.executable
            ))
        })??;
    blocking(move || mcp_hosting::write(&find_disabled_store(&data)?, &json!(ids))).await
}

fn find_disabled_store(data: &Path) -> Result<PathBuf> {
    let mut queue = VecDeque::from([data.join("projects")]);
    while let Some(dir) = queue.pop_front() {
        let mut entries = fs::read_dir(&dir)
            .map_err(|e| ProviderError::io_at(e, "scandir", &dir))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let kind = entry.file_type()?;
            if kind.is_dir() {
                queue.push_back(entry.path());
            } else if kind.is_file() && entry.file_name() == "mcp-disabled.json" {
                return Ok(entry.path());
            }
        }
    }
    Err(ProviderError::new(
        "Cursor did not create isolated MCP disabled store",
    ))
}
