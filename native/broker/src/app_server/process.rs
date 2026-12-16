use super::{AppServerCommand, Error, Result};
use crate::jsjson::node_utf8;
use futures::future::BoxFuture;
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{
    io,
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStderr, ChildStdout, Command},
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, timeout},
};

pub enum Event {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit {
        code: Option<i32>,
        signal: Option<String>,
    },
    Error(String),
}
pub trait AppServerProcessHandle: Send {
    fn write(&mut self, frame: String) -> Result<()>;
    /// Cancellation safe. Deadlines, lease renewal and cancellation can preempt this future.
    fn next(&mut self) -> BoxFuture<'_, Event>;
    fn close(&mut self) -> BoxFuture<'_, ()>;
}
pub trait AppServerSpawn: Send + Sync {
    fn spawn(&self, command: AppServerCommand) -> Result<Box<dyn AppServerProcessHandle>>;
}
pub struct StdioSpawn;
struct Process {
    child: Child,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    stdin: Option<mpsc::Sender<String>>,
    writer: Option<JoinHandle<io::Result<()>>>,
    exit: Option<(ExitStatus, Instant)>,
}
impl AppServerSpawn for StdioSpawn {
    fn spawn(&self, cmd: AppServerCommand) -> Result<Box<dyn AppServerProcessHandle>> {
        let mut child = Command::new(cmd.executable)
            .args(cmd.args)
            .current_dir(node_utf8(&cmd.cwd).as_ref())
            .env_clear()
            .envs(cmd.env.iter().map(|(k, v)| (k, node_utf8(v).into_owned())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                let detail = match e.kind() {
                    io::ErrorKind::NotFound => format!("spawn {} ENOENT", cmd.executable),
                    io::ErrorKind::PermissionDenied => format!("spawn {} EACCES", cmd.executable),
                    _ => e.to_string(),
                };
                Error::process(detail)
            })?;
        let mut input = child.stdin.take().expect("piped stdin");
        let (tx, mut rx) = mpsc::channel::<String>(8);
        let writer = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                input.write_all(line.as_bytes()).await?
            }
            input.shutdown().await
        });
        Ok(Box::new(Process {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            stdin: Some(tx),
            writer: Some(writer),
            exit: None,
        }))
    }
}
async fn read<R: tokio::io::AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buf: &mut [u8],
) -> io::Result<usize> {
    match pipe {
        Some(r) => r.read(buf).await,
        None => std::future::pending().await,
    }
}
impl Process {
    async fn receive(&mut self) -> Event {
        let mut out = vec![0; 16384];
        let mut err = vec![0; 4096];
        loop {
            if let Some((status, deadline)) = self.exit
                && ((self.stdout.is_none() && self.stderr.is_none()) || Instant::now() >= deadline)
            {
                return Event::Exit {
                    code: status.code(),
                    signal: status.signal().map(|n| {
                        Signal::try_from(n).map_or_else(|_| n.to_string(), |s| s.to_string())
                    }),
                };
            }
            tokio::select! {
                n=read(&mut self.stdout,&mut out)=>match n{
                    Ok(0)=>self.stdout=None,
                    Ok(n)=>{out.truncate(n);return Event::Stdout(out)},
                    Err(e)=>return Event::Error(e.to_string()),
                },
                n=read(&mut self.stderr,&mut err)=>match n{
                    Ok(0)=>self.stderr=None,
                    Ok(n)=>{err.truncate(n);return Event::Stderr(err)},
                    Err(e)=>return Event::Error(e.to_string()),
                },
                status=self.child.wait(),if self.exit.is_none()=>match status{
                    Ok(status)=>self.exit=Some((status,Instant::now()+Duration::from_millis(100))),
                    Err(e)=>return Event::Error(e.to_string()),
                },
                _=async{if let Some((_,deadline))=self.exit{tokio::time::sleep_until(deadline).await}},if self.exit.is_some()=>{},
                result=async{self.writer.as_mut().expect("guarded").await},if self.writer.is_some()=>{
                    self.writer=None;
                    if let Err(e)=result.map_err(io::Error::other).and_then(|v|v){return Event::Error(e.to_string())}
                }
            }
        }
    }
}
impl AppServerProcessHandle for Process {
    fn write(&mut self, line: String) -> Result<()> {
        self.stdin
            .as_ref()
            .ok_or_else(|| Error::process("stdin closed"))?
            .try_send(line)
            .map_err(Error::process)
    }
    fn next(&mut self) -> BoxFuture<'_, Event> {
        Box::pin(self.receive())
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.stdin.take();
            if let Some(mut writer) = self.writer.take()
                && timeout(Duration::from_millis(100), &mut writer)
                    .await
                    .is_err()
            {
                writer.abort()
            }
            if let Some(pid) = self.child.id() {
                let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
                if timeout(Duration::from_secs(1), self.child.wait())
                    .await
                    .is_err()
                {
                    let _ = self.child.kill().await;
                }
            }
        })
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            writer.abort()
        }
    }
}
