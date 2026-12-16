//! Injected provider commands. Called on a blocking worker, never on a
//! reactor thread. A fake can satisfy this port without starting any process.
use super::{Environment, Result};
use std::{io, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    runtime::Handle,
};

pub struct CommandRequest<'a> {
    pub executable: &'a str,
    pub args: &'a [&'a str],
    pub cwd: &'a str,
    /// None means inherit, matching the generic CLI listing command only.
    pub env: Option<&'a Environment>,
    pub timeout_ms: u64,
    pub max_buffer: usize,
}

#[derive(Default, Debug, Clone)]
pub struct CommandFailure {
    pub message: String,
    pub stderr: String,
    pub stdout: String,
}
impl From<String> for CommandFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            ..Default::default()
        }
    }
}

pub trait CommandRunner: Send + Sync {
    fn run(&self, request: CommandRequest<'_>) -> std::result::Result<String, CommandFailure>;
}

// P2-MERGE(rt-prov-b): implement this port using the separate orchestrator home.
pub trait CodexOrchestratorHome: Send + Sync {
    fn directory(&self) -> &str;
    fn prepare(&self) -> Result<()>;
}

pub struct HostCommandRunner(pub Handle);
impl CommandRunner for HostCommandRunner {
    fn run(&self, request: CommandRequest<'_>) -> std::result::Result<String, CommandFailure> {
        self.0.block_on(run(request))
    }
}

async fn read_bounded(
    stream: Option<impl AsyncRead + Unpin>,
    limit: usize,
    name: &str,
) -> io::Result<String> {
    let mut bytes = Vec::new();
    if let Some(stream) = stream {
        stream
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > limit {
            return Err(io::Error::other(format!(
                "{name} maxBuffer length exceeded"
            )));
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn run(request: CommandRequest<'_>) -> std::result::Result<String, CommandFailure> {
    let mut command = Command::new(request.executable);
    command
        .args(request.args)
        .current_dir(request.cwd)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = request.env {
        command.env_clear().envs(env);
    }
    let mut child = command.spawn().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => format!("spawn {} ENOENT", request.executable),
        io::ErrorKind::PermissionDenied => format!("spawn {} EACCES", request.executable),
        _ => e.to_string(),
    })?;
    let stdout = read_bounded(child.stdout.take(), request.max_buffer, "stdout");
    let stderr = read_bounded(child.stderr.take(), request.max_buffer, "stderr");
    let failure = || {
        format!(
            "Command failed: {} {}",
            request.executable,
            request.args.join(" ")
        )
    };
    let (stdout, stderr, status) =
        tokio::time::timeout(Duration::from_millis(request.timeout_ms), async {
            tokio::try_join!(stdout, stderr, child.wait())
        })
        .await
        .map_err(|_| format!("{}\n", failure()))?
        .map_err(|err| err.to_string())?;
    if status.success() {
        Ok(stdout)
    } else {
        Err(CommandFailure {
            message: format!("{}\n{stderr}", failure()),
            stderr,
            stdout,
        })
    }
}
