use super::super::Environment;
use super::{ProviderError, Result};
use crate::jsjson;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::timeout,
};

#[derive(Clone)]
pub struct ReaderCommand {
    pub executable: String,
    pub args: Vec<String>,
    pub timeout: Duration,
}
impl Default for ReaderCommand {
    fn default() -> Self {
        Self {
            executable: "codex".into(),
            args: vec!["app-server".into()],
            timeout: Duration::from_secs(10),
        }
    }
}
fn failure() -> ProviderError {
    ProviderError::coded(
        "CODEX_CONFIG_UNAVAILABLE",
        "Could not read effective Codex developer instructions",
    )
}
pub async fn read_codex_developer_instructions(
    cwd: &Path,
    env: &Environment,
    command: &ReaderCommand,
) -> Result<Option<String>> {
    let mut child = Command::new(&command.executable)
        .args(&command.args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failure())?;
    let result = timeout(command.timeout, read_config(&mut child, cwd)).await;
    drop(child.stdin.take());
    if let Some(id) = child.id() {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(id as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
    if timeout(Duration::from_millis(250), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    result.map_err(|_| failure())?.map_err(|_| failure())
}

async fn send(child: &mut Child, request: Value) -> Result<()> {
    let line = jsjson::stringify(&request)? + "\n";
    child
        .stdin
        .as_mut()
        .ok_or_else(failure)?
        .write_all(line.as_bytes())
        .await?;
    Ok(())
}
async fn read_config(child: &mut Child, cwd: &Path) -> Result<Option<String>> {
    send(child,json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"cyberdeck_config_reader","version":"1"}}})).await?;
    let mut initialized = false;
    let mut bytes = 0;
    let mut pending = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let n = child
            .stdout
            .as_mut()
            .ok_or_else(failure)?
            .read(&mut chunk)
            .await?;
        bytes += n;
        if n == 0 || bytes > 8 * 1024 * 1024 {
            return Err(failure());
        }
        for part in chunk[..n].split_inclusive(|b| *b == b'\n') {
            pending.extend_from_slice(part);
            if !part.ends_with(b"\n") {
                continue;
            }
            let line = String::from_utf8_lossy(&pending);
            if !line.trim().is_empty() {
                let frame = jsjson::document(&line)?;
                if frame.is_null() {
                    return Err(failure());
                }
                if frame["id"] == 1 && !initialized {
                    if frame.get("error").is_some() || frame.get("result").is_none() {
                        return Err(failure());
                    }
                    initialized = true;
                    send(child, json!({"method":"initialized"})).await?;
                    send(child,json!({"id":2,"method":"config/read","params":{"cwd":cwd,"includeLayers":false}})).await?;
                } else if frame["id"] == 2 {
                    let config = &frame["result"]["config"];
                    if frame.get("error").is_some()
                        || config.is_null()
                        || config == false
                        || config == 0
                        || config == ""
                    {
                        return Err(failure());
                    }
                    return match &config["developer_instructions"] {
                        Value::String(value) => Ok(Some(value.clone())),
                        Value::Null => Ok(None),
                        _ => Err(failure()),
                    };
                }
            }
            pending.clear();
        }
    }
}
