//! Run one operator-provided line with a private status/cwd sentinel on stdout.
use super::contract::{RegistryError, Result};
use indexmap::IndexMap;
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use rand::{TryRngCore, rngs::OsRng};
use std::{
    io,
    os::unix::process::{CommandExt, ExitStatusExt},
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

pub const INTERRUPT_GRACE_MS: u64 = 2000;
pub struct ShellCommandRequest {
    pub command: String,
    pub cwd: PathBuf,
    pub shell: Option<String>,
    pub env: Option<IndexMap<String, String>>,
    pub signal: CancellationToken,
}
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellCommandResult {
    pub exit_status: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}
pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_./:@-".contains(&c))
    {
        return arg.into();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}
fn script(command: &str, marker: &str) -> String {
    format!(
        "{command}\n__cyberdeck_status=$?\nprintf '\\n%s\\n%s\\n%s' '{marker}' \"$__cyberdeck_status\" \"$PWD\""
    )
}
struct Sentinel {
    separator: String,
    pending: String,
    tail: Option<String>,
    overflow: bool,
}
impl Sentinel {
    fn new(marker: &str) -> Self {
        Self {
            separator: format!("\n{marker}\n"),
            pending: String::new(),
            tail: None,
            overflow: false,
        }
    }
    fn append(&mut self, chunk: &str, emit: &impl Fn(&str)) {
        if let Some(tail) = &mut self.tail {
            if tail.len() + chunk.len() > 64 * 1024 {
                self.overflow = true;
                return;
            }
            tail.push_str(chunk);
            return;
        }
        self.pending.push_str(chunk);
        if let Some(i) = self.pending.find(&self.separator) {
            if i > 0 {
                emit(&self.pending[..i])
            }
            self.tail = Some(self.pending.split_off(i + self.separator.len()));
            self.pending.clear();
            return;
        }
        let limit = self.pending.len().min(self.separator.len() - 1);
        let held = (1..=limit)
            .rev()
            .find(|&n| self.pending.ends_with(&self.separator[..n]))
            .unwrap_or(0);
        let end = self.pending.len() - held;
        if end > 0 {
            emit(&self.pending[..end]);
            self.pending.drain(..end);
        }
    }
    async fn finish(self, status: i32, emit: &impl Fn(&str)) -> ShellCommandResult {
        let mut result = ShellCommandResult {
            exit_status: status,
            cwd: None,
        };
        let Some(tail) = self.tail else {
            if !self.pending.is_empty() {
                emit(&self.pending)
            }
            return result;
        };
        let Some((code, path)) = tail.split_once('\n') else {
            return result;
        };
        if let Ok(code) = code.trim().parse() {
            result.exit_status = code
        }
        let path = PathBuf::from(path);
        if !self.overflow
            && path.is_absolute()
            && tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_dir())
        {
            result.cwd = Some(path)
        }
        result
    }
}
async fn pump(mut input: impl AsyncRead + Unpin, mut emit: impl FnMut(&str)) -> io::Result<()> {
    let mut buf = vec![0; 16384];
    let mut carry = 0;
    loop {
        let n = input.read(&mut buf[carry..]).await?;
        if n == 0 {
            if carry != 0 {
                emit("�")
            }
            return Ok(());
        }
        let end = n + carry;
        carry = 0;
        let mut bytes = &buf[..end];
        while !bytes.is_empty() {
            match std::str::from_utf8(bytes) {
                Ok(s) => {
                    emit(s);
                    break;
                }
                Err(e) => {
                    if e.valid_up_to() > 0 {
                        emit(std::str::from_utf8(&bytes[..e.valid_up_to()]).expect("valid prefix"))
                    }
                    bytes = &bytes[e.valid_up_to()..];
                    if let Some(n) = e.error_len() {
                        emit("�");
                        bytes = &bytes[n..]
                    } else {
                        carry = bytes.len();
                        break;
                    }
                }
            }
        }
        buf.copy_within(end - carry..end, 0);
    }
}
fn signal_group(pid: i32, signal: Signal) {
    if pid > 1 && kill(Pid::from_raw(-pid), signal).is_err() {
        let _ = kill(Pid::from_raw(pid), signal);
    }
}
pub async fn run_shell_command(
    request: ShellCommandRequest,
    emit: impl Fn(&str) + Send + Sync,
) -> Result<ShellCommandResult> {
    let shell = request
        .shell
        .or_else(|| std::env::var("SHELL").ok())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RegistryError::new("SHELL_UNSET", "No login shell is set in $SHELL"))?;
    let mut nonce = [0u8; 32];
    OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let marker = hex::encode(nonce);
    let mut sentinel = Sentinel::new(&marker);
    let mut cmd = Command::new(shell);
    cmd.arg("-lc")
        .arg(script(&request.command, &marker))
        .current_dir(request.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = request.env {
        cmd.env_clear().envs(env);
    }
    // SAFETY: setsid is async-signal-safe and touches no shared Rust state after fork.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = tokio::task::spawn_blocking(move || tokio::process::Command::from(cmd).spawn())
        .await
        .map_err(io::Error::other)??;
    let pid = child.id().unwrap_or(0) as i32;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing stderr"))?;
    let status = {
        let close = async {
            let (status, out, err) = tokio::join!(
                child.wait(),
                pump(stdout, |s| sentinel.append(s, &emit)),
                pump(stderr, &emit)
            );
            out?;
            err?;
            status
        };
        tokio::pin!(close);
        tokio::select! {
            biased;
            _=request.signal.cancelled()=>{
                signal_group(pid,Signal::SIGINT);
                match tokio::time::timeout(Duration::from_millis(INTERRUPT_GRACE_MS),&mut close).await{
                    Ok(result)=>result,
                    Err(_)=>{signal_group(pid,Signal::SIGKILL);close.await}
                }
            }
            result=&mut close=>result,
        }?
    };
    let code = status.code().unwrap_or_else(|| match status.signal() {
        Some(n @ (2 | 3 | 9 | 15)) => 128 + n,
        Some(_) => 129,
        None => 1,
    });
    Ok(sentinel.finish(code, &emit).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    #[tokio::test]
    async fn typescript_golden_scripts_and_split_sentinel() {
        let cases =
            crate::jsjson::parse(include_str!("../../tests/oracles/rt-spine/shell.json")).unwrap();
        let marker = "ab".repeat(32);
        for case in cases.as_array().unwrap() {
            let cmd = case["command"].as_str().unwrap();
            assert_eq!(shell_quote(cmd), case["quote"]);
            assert_eq!(script(cmd, &marker), case["script"]);
            let mut s = Sentinel::new(&marker);
            let output = RefCell::new(Vec::new());
            let emit = |s: &str| output.borrow_mut().push(s.to_owned());
            s.append("first\nab", &emit);
            emit("stderr");
            s.append("cd\n", &emit);
            s.append(&marker[..39], &emit);
            s.append(&format!("{}\n17\n/", &marker[39..]), &emit);
            let result = s.finish(0, &emit).await;
            assert_eq!(serde_json::json!(output.into_inner()), case["output"]);
            assert_eq!(serde_json::json!(result), case["result"]);
        }
    }
    #[tokio::test]
    async fn shell_reports_status_and_pwd() {
        let home = tempfile::tempdir().unwrap();
        let request = ShellCommandRequest {
            command: "cd / && printf 'ok'; false # comment".into(),
            cwd: home.path().into(),
            shell: Some("/bin/sh".into()),
            env: Some(IndexMap::from([(
                "HOME".into(),
                home.path().to_string_lossy().to_string(),
            )])),
            signal: CancellationToken::new(),
        };
        let output = parking_lot::Mutex::new(String::new());
        let result = run_shell_command(request, |chunk| output.lock().push_str(chunk))
            .await
            .unwrap();
        assert_eq!(
            result,
            ShellCommandResult {
                exit_status: 1,
                cwd: Some("/".into())
            }
        );
        assert!(output.lock().ends_with("ok"));
    }
    #[tokio::test]
    async fn interrupted_own_group_escalates_and_drains_inherited_pipes() {
        let home = tempfile::tempdir().unwrap();
        let token = CancellationToken::new();
        let request = ShellCommandRequest {
            command: "trap '' INT; printf 'ready\\n'; /bin/sleep 12".into(),
            cwd: home.path().into(),
            shell: Some("/bin/sh".into()),
            env: Some(IndexMap::from([(
                "HOME".into(),
                home.path().to_string_lossy().to_string(),
            )])),
            signal: token.clone(),
        };
        let output = parking_lot::Mutex::new(String::new());
        let start = tokio::time::Instant::now();
        let result = run_shell_command(request, |chunk| {
            let mut out = output.lock();
            out.push_str(chunk);
            if out.contains("ready") {
                token.cancel();
            }
        })
        .await
        .unwrap();
        assert_eq!(
            result,
            ShellCommandResult {
                exit_status: 137,
                cwd: None
            }
        );
        assert!(start.elapsed() >= Duration::from_millis(INTERRUPT_GRACE_MS));
    }
}
