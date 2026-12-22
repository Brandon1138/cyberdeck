//! Injected provider commands. Called on a blocking worker, never on a
//! reactor thread. A fake can satisfy this port without starting any process.
use super::{Environment, Result};
use std::{io, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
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
    fn run_with_input(
        &self,
        _request: CommandRequest<'_>,
        _input: &[u8],
    ) -> std::result::Result<String, CommandFailure> {
        Err("Listing input unavailable".to_owned().into())
    }
}

pub trait CodexOrchestratorHome: Send + Sync {
    fn directory(&self) -> &str;
    fn prepare(&self) -> Result<()>;
}

pub struct HostCommandRunner(pub Handle);
impl CommandRunner for HostCommandRunner {
    fn run(&self, request: CommandRequest<'_>) -> std::result::Result<String, CommandFailure> {
        self.0.block_on(run(request, None))
    }
    fn run_with_input(
        &self,
        request: CommandRequest<'_>,
        input: &[u8],
    ) -> std::result::Result<String, CommandFailure> {
        self.0.block_on(run(request, Some(input)))
    }
}

async fn read_bounded(
    stream: Option<impl AsyncRead + Unpin>,
    limit: usize,
    name: &str,
    bytes: &mut Vec<u8>,
) -> io::Result<()> {
    if let Some(stream) = stream {
        stream
            .take((limit as u64).saturating_add(1))
            .read_to_end(bytes)
            .await?;
        if bytes.len() > limit {
            return Err(io::Error::other(format!(
                "{name} maxBuffer length exceeded"
            )));
        }
    }
    Ok(())
}

async fn run(
    request: CommandRequest<'_>,
    input: Option<&[u8]>,
) -> std::result::Result<String, CommandFailure> {
    let mut command = Command::new(request.executable);
    command
        .args(request.args)
        .current_dir(request.cwd)
        .kill_on_drop(true)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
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
    // Keep partial pipe data alive when timeout drops the read futures.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let stdout = read_bounded(child.stdout.take(), request.max_buffer, "stdout", &mut out);
    let stderr = read_bounded(child.stderr.take(), request.max_buffer, "stderr", &mut err);
    let pipe = child.stdin.take();
    let send = async move {
        if let (Some(mut pipe), Some(bytes)) = (pipe, input) {
            pipe.write_all(bytes).await?;
        }
        Ok::<(), io::Error>(())
    };
    let failure = || {
        format!(
            "Command failed: {} {}",
            request.executable,
            request.args.join(" ")
        )
    };
    let result = tokio::time::timeout(Duration::from_millis(request.timeout_ms), async {
        tokio::try_join!(stdout, stderr, send, child.wait())
    })
    .await;
    if !matches!(result, Ok(Ok(_))) {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    let stdout = String::from_utf8_lossy(&out).into_owned();
    let message = match result {
        Ok(Ok((_, _, _, status))) if status.success() => return Ok(stdout),
        Ok(Err(e)) => return Err(e.to_string().into()),
        _ => failure(),
    };
    let stderr = String::from_utf8_lossy(&err).into_owned();
    Err(CommandFailure {
        message: format!("{message}\n{stderr}"),
        stderr,
        stdout,
    })
}
