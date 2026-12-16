//! Read-only host retirement evidence. Failure to prove absence always holds recovery.
use super::{contract::*, timestamp};
use crate::jsjson;
use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{fs, io::AsyncReadExt, process::Command};

pub fn host_process_group_absent(pid: i64, group: i64) -> bool {
    let absent = |target| kill(Pid::from_raw(target), None) == Err(Errno::ESRCH);
    pid > 1
        && pid == group
        && pid <= i32::MAX as i64
        && absent(pid as i32)
        && absent(-(group as i32))
}

pub fn is_legacy_host_pty(r: &Value) -> bool {
    let plan = &r["launchRecord"];
    let Some(args) = plan["args"].as_array() else {
        return false;
    };
    r["provider"] == "codex"
        && r["kind"] == "orchestrator"
        && r["executor"] == "host"
        && r["codexActorMarker"] == true
        && r.get("recoveryProcessGroup").is_none()
        && r["exitCode"] == -1
        && matches!(
            r["executionState"].as_str(),
            Some("cancelled" | "exited" | "failed")
        )
        && r["pid"].as_i64().is_some_and(|p| p > 1)
        && plan["mode"] == "launch"
        && plan["transport"] == "pty"
        && args
            .first()
            .and_then(Value::as_str)
            .is_some_and(|s| s.ends_with("/providers/codex/remote-mcp-launch.js"))
        && args.get(1).is_some_and(|v| v == "--actor-session")
        && args.get(2) == r.get("id")
        && args
            .windows(2)
            .any(|p| p[0] == "--remote" && p[1] == "unix://")
}
pub trait LoadedThreadProbe: Send + Sync {
    fn daemon_empty<'a>(&'a self, socket: &'a Path) -> Task<'a, bool>;
}
fn unavailable() -> RegistryError {
    let code = "STRIGOI_LEGACY_RETIREMENT_EVIDENCE_UNAVAILABLE";
    RegistryError::new(code, code)
}
async fn pid_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    const LIMIT: u64 = 64 * 1024;
    let mut raw = vec![];
    fs::File::open(path)
        .await?
        .take(LIMIT + 1)
        .read_to_end(&mut raw)
        .await?;
    if raw.len() as u64 > LIMIT {
        return Err(std::io::Error::other(unavailable()));
    }
    Ok(raw)
}
async fn output(executable: &str, args: &[&str], max: u64) -> Result<String> {
    tokio::time::timeout(Duration::from_millis(1000), async {
        let mut child = Command::new(executable)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut buf = vec![];
        child
            .stdout
            .take()
            .ok_or_else(unavailable)?
            .take(max + 1)
            .read_to_end(&mut buf)
            .await?;
        if buf.len() as u64 > max || !child.wait().await?.success() {
            return Err(unavailable());
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    })
    .await
    .map_err(|_| unavailable())?
}
fn daemon_pid(daemon: &Value) -> Result<i64> {
    let id = &daemon["processIdentity"];
    let nonempty = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    if !nonempty(&daemon["processStartTime"])
        || !nonempty(&id["bootId"])
        || id["uniqueId"].as_i64().is_none()
        || !id["startSeconds"].is_number()
        || !id["startMicroseconds"].is_number()
    {
        return Err(unavailable());
    }
    daemon["pid"]
        .as_i64()
        .filter(|pid| *pid >= 2)
        .ok_or_else(unavailable)
}
fn matches_daemon(
    daemon: &Value,
    home: &Path,
    socket: &Path,
    processes: &str,
    sockets: &str,
) -> bool {
    let Ok(pid) = daemon_pid(daemon) else {
        return false;
    };
    let prefix = format!("{}/packages/app-server-daemon/", home.display());
    let mut servers = processes.lines().filter(|s| {
        s.contains(&prefix) && s.contains(" app-server ") && s.contains("--managed-daemon")
    });
    let normalize = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let expected = format!(
        "{pid} {} ",
        normalize(daemon["processStartTime"].as_str().unwrap_or_default())
    );
    let name = format!("n{}", socket.display());
    servers
        .next()
        .is_some_and(|s| normalize(s).starts_with(&expected))
        && servers.next().is_none()
        && sockets.lines().any(|s| s == name)
}
pub async fn probe_legacy_codex_retirement(
    record: &Value,
    home: &Path,
    probe: &dyn LoadedThreadProbe,
) -> Result<Value> {
    let pid = record["pid"].as_i64().unwrap_or_default();
    if !cfg!(target_os = "macos")
        || !is_legacy_host_pty(record)
        || !host_process_group_absent(pid, pid)
    {
        return Err(unavailable());
    }
    let pid_file = home.join("app-server-daemon/daemon.pid");
    let link = home.join("app-server-control/app-server-control.sock");
    let (raw, socket, canonical) = tokio::try_join!(
        pid_bytes(&pid_file),
        fs::canonicalize(&link),
        fs::canonicalize(home)
    )?;
    let daemon = jsjson::parse_slice(&raw).map_err(|_| unavailable())?;
    let daemon_pid = daemon_pid(&daemon)?;
    let id = daemon_pid.to_string();
    let args = ["-a", "-p", &id, "-U", "-Fn"];
    let (ps, sockets) = tokio::try_join!(
        output(
            "/bin/ps",
            &["-axo", "pid=,lstart=,command="],
            4 * 1024 * 1024
        ),
        output("/usr/sbin/lsof", &args, 1024 * 1024)
    )?;
    // P2-MERGE(rt-prov-b): provide codexDaemonHasNoLoadedThreads for this exact canonical socket.
    if !matches_daemon(&daemon, &canonical, &socket, &ps, &sockets)
        || !probe.daemon_empty(&socket).await?
    {
        return Err(unavailable());
    }
    let (after, after_socket) = tokio::try_join!(pid_bytes(&pid_file), fs::canonicalize(&link))?;
    if raw != after || socket != after_socket || !host_process_group_absent(pid, pid) {
        return Err(unavailable());
    }
    let digest = Sha256::digest(jsjson::to_vec(&daemon).map_err(|_| unavailable())?);
    Ok(
        json!({"kind":"host-group-absent-and-managed-daemon-empty","observedAt":timestamp(),"homeDirectory":canonical,
        "socketPath":socket,"daemonPid":daemon_pid,"daemonIdentitySha256":hex::encode(digest)}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_retirement_holds() {
        assert!(!host_process_group_absent(1, 1));
        assert!(!host_process_group_absent(2, 3));
        assert!(!host_process_group_absent(i64::MAX, i64::MAX));
        let daemon = json!({"pid":22,"processStartTime":"Tue Nov  2","processIdentity":{"bootId":"id","uniqueId":1,"startSeconds":1,"startMicroseconds":2}});
        let line =
            " 22 Tue Nov  2 /home/packages/app-server-daemon/my app-server --managed-daemon\n";
        let check = |ps: &str, sockets: &str| {
            matches_daemon(&daemon, Path::new("/home"), Path::new("/sock"), ps, sockets)
        };
        assert!(check(line, "n/sock"));
        assert!(!check(&line.repeat(2), "n/sock"));
        assert!(!check(line, "n/other"));
    }
}
