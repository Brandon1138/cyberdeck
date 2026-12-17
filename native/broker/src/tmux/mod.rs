//! Presentation only. Every invocation, including ps and Git, uses the injected executor.
mod cockpit;
mod shell;
pub use cockpit::*;
pub use shell::*;

use futures::future::BoxFuture;
use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub code: Option<&'static str>,
    pub message: String,
}
impl Error {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code: (!code.is_empty()).then_some(code),
            message: message.into(),
        }
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::new("", e.to_string())
    }
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Capture,
    Ignore,
    Inherit,
    TrustedGit,
}

#[derive(Default, Debug)]
pub struct Output {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
}
impl Output {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }
    pub(crate) fn require(self, action: &str) -> Result<String> {
        if self.success() {
            Ok(self.stdout)
        } else {
            Err(Error::new("", format!("tmux failed to {action}")))
        }
    }
}

pub trait Executor: Send + Sync {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: &'a [&'a str],
        mode: Mode,
    ) -> BoxFuture<'a, Output>;
}
pub struct SystemExecutor;
impl Executor for SystemExecutor {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: &'a [&'a str],
        mode: Mode,
    ) -> BoxFuture<'a, Output> {
        Box::pin(async move {
            execute(command, args, mode)
                .await
                .unwrap_or_else(|e| Output {
                    error: Some(e.to_string()),
                    ..Default::default()
                })
        })
    }
}

async fn capture(
    reader: impl AsyncRead + Unpin,
    limit: u64,
    stream: &str,
) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other(format!(
            "{stream} maxBuffer length exceeded"
        )));
    }
    Ok(crate::jsjson::from_utf16(
        String::from_utf8_lossy(&bytes).encode_utf16(),
    ))
}

async fn execute(program: &str, args: &[&str], mode: Mode) -> std::io::Result<Output> {
    let mut cmd = Command::new(crate::jsjson::node_utf8(program).as_ref());
    cmd.args(
        args.iter()
            .map(|s| crate::jsjson::node_utf8(s).into_owned()),
    )
    .kill_on_drop(true);
    if mode == Mode::Ignore {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
    if matches!(mode, Mode::Ignore | Mode::Inherit) {
        return Ok(Output {
            status: cmd.status().await?.code(),
            ..Default::default()
        });
    }
    let limit = if mode == Mode::TrustedGit {
        trusted_git_environment(&mut cmd);
        16 * 1024 * 1024
    } else {
        1024 * 1024
    };
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = child.stdout.take().expect("piped stdout");
    let err = child.stderr.take().expect("piped stderr");
    let collect = async {
        let (status, stdout, stderr) = tokio::try_join!(
            child.wait(),
            capture(out, limit, "stdout"),
            capture(err, limit, "stderr")
        )?;
        Ok(Output {
            status: status.code(),
            stdout,
            stderr,
            error: None,
        })
    };
    if mode == Mode::TrustedGit {
        tokio::time::timeout(Duration::from_secs(30), collect).await?
    } else {
        collect.await
    }
}

// src/runtime/execution/trusted-git.ts. No inherited variables or optional locks.
fn trusted_git_environment(cmd: &mut Command) {
    let overrides = [
        ("core.hooksPath", "/dev/null"),
        ("core.fsmonitor", "false"),
        ("core.sshCommand", "/usr/bin/false"),
        ("credential.helper", ""),
        ("protocol.allow", "never"),
        ("protocol.file.allow", "always"),
        ("submodule.recurse", "false"),
        ("core.attributesFile", "/dev/null"),
        ("diff.external", ""),
    ];
    cmd.env_clear()
        .envs([
            ("PATH", "/usr/bin:/bin:/opt/homebrew/bin"),
            ("HOME", "/dev/null"),
            ("LC_ALL", "C"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ])
        .env("GIT_CONFIG_COUNT", overrides.len().to_string());
    for (i, (k, v)) in overrides.into_iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k)
            .env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
}

pub(crate) async fn tmux(exec: &dyn Executor, args: &[&str], mode: Mode) -> Output {
    exec.run("tmux", args, mode).await
}
pub(crate) fn pane_index(id: &str) -> Option<&str> {
    id.trim_matches(crate::tmux::js_space)
        .strip_prefix('%')
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}
/// Node path.resolve is lexical and does not follow symlinks.
pub(crate) fn resolve(path: &Path) -> Result<String> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut result = PathBuf::new();
    for component in absolute.components() {
        if component == Component::ParentDir {
            result.pop();
        } else {
            result.push(component);
        }
    }
    Ok(result.to_string_lossy().into_owned())
}

// JS trim excludes NEXT LINE and includes the byte order mark.
pub(crate) fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}
