//! PTY-owned launcher. Signal forwarding belongs in this child process only,
//! never in the long-running broker. P2-MERGE(rt-prov-a): select this entry
//! from the durable PTY launcher with the same arguments as remote-mcp-launch.
use super::super::{CyberdeckMcpLaunch, Environment};
use super::{
    ProviderError, Result,
    remote_mcp_bridge::{BridgeOptions, open_codex_remote_mcp_bridge},
};
use crate::jsjson;
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{os::unix::process::ExitStatusExt, path::PathBuf, process::Stdio};
use tokio::{
    process::Command,
    signal::unix::{SignalKind, signal},
};

pub fn parse_launcher(
    args: &[String],
    home_directory: PathBuf,
) -> Result<(BridgeOptions, Vec<String>)> {
    let has_mcp = args.get(2).is_some_and(|s| s == "--mcp-node");
    let sep = if has_mcp { 6 } else { 2 };
    let arg = |i: usize| args.get(i).map_or("", String::as_str);
    if arg(0) != "--actor-session"
        || arg(1).is_empty()
        || arg(sep) != "--"
        || has_mcp && (arg(3).is_empty() || arg(4) != "--mcp-cli" || arg(5).is_empty())
    {
        return Err(ProviderError::new(
            "Invalid Codex orchestrator MCP launcher arguments",
        ));
    }
    Ok((
        BridgeOptions {
            home_directory,
            session_id: arg(1).into(),
            mcp: has_mcp.then(|| CyberdeckMcpLaunch {
                node_path: arg(3).into(),
                cli_path: arg(5).into(),
            }),
            ..Default::default()
        },
        args[sep + 1..].to_vec(),
    ))
}

pub fn launch_overrides(o: &mut BridgeOptions, args: &[String]) -> Result<usize> {
    let index = args
        .iter()
        .position(|v| v == "--remote")
        .map(|i| i + 1)
        .filter(|&i| args.get(i).is_some_and(|s| s == "unix://"))
        .ok_or_else(|| {
            ProviderError::new("Codex orchestrator MCP requires its dedicated local app-server")
        })?;
    let end = args.iter().position(|v| v == "--").unwrap_or(args.len());
    for (i, key) in args[..end].iter().enumerate() {
        if matches!(key.as_str(), "-c" | "--config")
            && let Some(s) = args
                .get(i + 1)
                .and_then(|v| v.strip_prefix("developer_instructions="))
        {
            let value = jsjson::document(s)
                .map_err(|e| ProviderError::new(jsjson::syntax_message(s, &e)))?;
            o.developer_instructions = Some(
                value
                    .as_str()
                    .ok_or_else(|| ProviderError::new("Invalid Codex developer instructions"))?
                    .into(),
            );
        }
    }
    Ok(index)
}

pub async fn run_codex_remote_mcp_launch(
    options: BridgeOptions,
    args: Vec<String>,
    env: &Environment,
) -> Result<i32> {
    launch_with("codex", options, args, env).await
}

/// Entrypoint for the PTY helper. Only the executable boundary writes stderr.
pub async fn launcher_main(args: &[String], env: &Environment) -> Result<i32> {
    let home = env
        .get("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            env.get("HOME")
                .map(PathBuf::from)
                .or_else(std::env::home_dir)
                .map(|p| p.join(".codex"))
        })
        .ok_or_else(|| ProviderError::new("Missing home directory"))?;
    let (options, native) = parse_launcher(args, home)?;
    run_codex_remote_mcp_launch(options, native, env).await
}

pub(super) async fn launch_with(
    executable: &str,
    mut options: BridgeOptions,
    mut args: Vec<String>,
    env: &Environment,
) -> Result<i32> {
    let index = launch_overrides(&mut options, &args)?;
    let mut bridge = open_codex_remote_mcp_bridge(options).await?;
    args[index] = bridge.address.clone();
    let result = run_child(executable, &args, env).await;
    bridge.close().await?;
    result
}
async fn run_child(executable: &str, args: &[String], env: &Environment) -> Result<i32> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut child = Command::new(executable)
        .args(args.iter().map(|s| jsjson::node_utf8(s).into_owned()))
        .env_clear()
        .envs(env)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    loop {
        let sig = tokio::select! {
            status=child.wait()=>{
                let status=status?;
                return Ok(status.code().unwrap_or_else(||match status.signal(){Some(2)=>130,Some(1)=>129,_=>143}))
            }
            _=interrupt.recv()=>Signal::SIGINT,
            _=terminate.recv()=>Signal::SIGTERM,
            _=hangup.recv()=>Signal::SIGHUP,
        };
        if let Some(id) = child.id() {
            let _ = kill(Pid::from_raw(id as i32), sig);
        }
    }
}
/// Build the PTY helper's argument boundary for both the packaged JS entry
/// and a native entry. The optional prefix is supplied by the top-level adapter.
pub fn launcher_args(
    prefix: &[String],
    actor: &str,
    mcp: Option<&CyberdeckMcpLaunch>,
    native: &[String],
) -> Vec<String> {
    let mut args = prefix.to_vec();
    args.extend(["--actor-session".into(), actor.into()]);
    if let Some(m) = mcp {
        args.extend([
            "--mcp-node".into(),
            m.node_path.clone(),
            "--mcp-cli".into(),
            m.cli_path.clone(),
        ]);
    }
    args.push("--".into());
    args.extend_from_slice(native);
    args
}
