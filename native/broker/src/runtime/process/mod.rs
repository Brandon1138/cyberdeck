//! Host transport. A synchronous write admits a complete frame to the bounded
//! nonblocking writer. Reads never wait for clients or allocate a replay snapshot.
mod pipe;
mod pty;
pub mod resident;

use super::contract::*;
use bytes::Bytes;
use indexmap::IndexMap;
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    io,
    os::unix::process::ExitStatusExt,
    process::{Command, ExitStatus},
    sync::Arc,
};
use tokio::{
    process::Child,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
};

pub struct PtyReplayBuffer {
    capacity: usize,
    data: VecDeque<u8>,
}
impl PtyReplayBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            data: VecDeque::new(),
        }
    }
    pub(super) fn reset(&mut self, prior: &[u8]) {
        self.data.clear();
        self.append(prior);
    }
    pub fn append(&mut self, chunk: &[u8]) {
        let retained = &chunk[chunk.len().saturating_sub(self.capacity)..];
        let drop = self
            .data
            .len()
            .saturating_sub(self.capacity - retained.len());
        self.data.drain(..drop);
        self.data.extend(retained);
    }
    pub fn snapshot(&self) -> Bytes {
        let (left, right) = self.data.as_slices();
        let mut v = Vec::with_capacity(self.data.len());
        v.extend_from_slice(left);
        v.extend_from_slice(right);
        Bytes::from(v)
    }
}

struct Stream {
    replay: PtyReplayBuffer,
    next: u64,
    sinks: IndexMap<u64, Sink>,
    exit: Option<ProcessExit>,
}
impl Stream {
    fn emit(&mut self, event: &RuntimeEvent) -> Vec<Sink> {
        if self.exit.is_some() {
            return Vec::new();
        }
        match event {
            RuntimeEvent::Output(bytes) => self.replay.append(bytes),
            RuntimeEvent::Exit(exit) => self.exit = Some(*exit),
            RuntimeEvent::Failed(_) => {}
        }
        self.sinks.values().cloned().collect()
    }
}
type WriteFrame = (Bytes, OwnedSemaphorePermit);
struct Process {
    stream: Arc<Mutex<Stream>>,
    pid: u32,
    // Serializes callbacks from pipe stdout and stderr. Never hold the replay lock across a callback.
    dispatch: Mutex<()>,
    alive: Mutex<bool>,
    tty: Option<pty::Terminal>,
    tx: Option<mpsc::Sender<WriteFrame>>,
    budget: Arc<Semaphore>,
}
impl Process {
    fn new(
        pid: u32,
        replay: usize,
        terminal: Option<(pty::Terminal, mpsc::Sender<WriteFrame>)>,
    ) -> Arc<Self> {
        let (tty, tx) = terminal.unzip();
        Arc::new(Self {
            stream: Arc::new(Mutex::new(Stream {
                replay: PtyReplayBuffer::new(replay),
                next: 0,
                sinks: IndexMap::new(),
                exit: None,
            })),
            pid,
            dispatch: Mutex::new(()),
            alive: Mutex::new(pid > 1),
            tty,
            tx,
            budget: Arc::new(Semaphore::new(8 * 1024 * 1024)),
        })
    }
    fn emit(&self, event: RuntimeEvent) {
        let _order = self.dispatch.lock();
        let sinks = self.stream.lock().emit(&event);
        for listener in sinks {
            listener(event.clone())
        }
    }
    async fn wait(&self, child: &mut Child) -> io::Result<ExitStatus> {
        // Exclude signalling a reused pid from the instant waitpid reaps it.
        let mut wait = std::pin::pin!(child.wait());
        std::future::poll_fn(|cx| {
            let mut alive = self.alive.lock();
            let status = wait.as_mut().poll(cx);
            if status.is_ready() {
                *alive = false;
            }
            status
        })
        .await
    }
}
impl ProviderSessionTerminal for Process {
    fn snapshot(&self) -> Bytes {
        self.stream.lock().replay.snapshot()
    }
    fn write(&self, data: Bytes) -> Result<()> {
        let tx = self.tx.as_ref().ok_or_else(|| {
            RegistryError::new(
                "RUNTIME_ERROR",
                "Headless Scout processes do not accept interactive input",
            )
        })?;
        if !*self.alive.lock() {
            return Err(closed());
        }
        if data.is_empty() {
            return Ok(());
        }
        let data = if std::str::from_utf8(&data).is_ok() {
            data
        } else {
            Bytes::from(String::from_utf8_lossy(&data).into_owned())
        };
        let full = || RegistryError::new("SESSION_BUSY", "Session input buffer is full");
        let permit = self
            .budget
            .clone()
            .try_acquire_many_owned(data.len().try_into().map_err(|_| full())?)
            .map_err(|_| full())?;
        tx.try_send((data, permit)).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => full(),
            mpsc::error::TrySendError::Closed(_) => closed(),
        })
    }
}
fn closed() -> RegistryError {
    RegistryError::new(
        "SESSION_NOT_ACTIVE",
        "Session runtime is not active; resume it before use",
    )
}
impl SessionRuntime for Process {
    fn pid(&self) -> u32 {
        self.pid
    }
    fn recovery_process_group(&self) -> Option<u32> {
        self.tty.as_ref().map(|_| self.pid)
    }
    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        if let Some(tty) = &self.tty {
            tty.resize(cols, rows)?
        }
        Ok(())
    }
    fn kill(&self, signal: Option<Signal>) -> Result<()> {
        let alive = self.alive.lock();
        if *alive {
            // node-pty UnixTerminal.kill targets the child, not -pid. The shell
            // command wrapper has separate group semantics (see shell.rs).
            let signal = signal.unwrap_or(if self.tty.is_some() {
                Signal::SIGHUP
            } else {
                Signal::SIGTERM
            });
            if let Err(e) = kill(Pid::from_raw(self.pid as i32), signal)
                && e != nix::errno::Errno::ESRCH
            {
                return Err(io::Error::from(e).into());
            }
        }
        Ok(())
    }
    fn subscribe(&self, sink: Sink) -> (Bytes, Subscription) {
        let mut s = self.stream.lock();
        let replay = s.replay.snapshot();
        let id = s.next;
        s.next += 1;
        s.sinks.insert(id, sink);
        let weak = Arc::downgrade(&self.stream);
        if let Some(exit) = s.exit {
            let weak = weak.clone();
            tokio::spawn(async move {
                tokio::task::yield_now().await;
                let sink = weak
                    .upgrade()
                    .and_then(|stream| stream.lock().sinks.get(&id).cloned());
                if let Some(sink) = sink {
                    sink(RuntimeEvent::Exit(exit))
                }
            });
        }
        (
            replay,
            Subscription::new(move || {
                if let Some(stream) = weak.upgrade() {
                    stream.lock().sinks.shift_remove(&id);
                }
            }),
        )
    }
}

fn command(spec: &ProviderLaunchSpec) -> Command {
    let mut cmd = Command::new(crate::jsjson::node_utf8(&spec.executable).as_ref());
    for arg in &spec.args {
        cmd.arg(crate::jsjson::node_utf8(arg).as_ref());
    }
    cmd.current_dir(&spec.cwd).env_clear();
    for (key, value) in &spec.env {
        cmd.env(key, crate::jsjson::node_utf8(value).as_ref());
    }
    cmd
}
pub async fn create_session_runtime(
    spec: &ProviderLaunchSpec,
    replay_bytes: usize,
) -> Result<RuntimeHandle> {
    let spec = spec.clone();
    tokio::task::spawn_blocking(move || spawn_host(&spec, replay_bytes))
        .await
        .map_err(|e| RegistryError::new("RUNTIME_ERROR", e.to_string()))?
}

/// Only for a caller already on a blocking worker, under final launch authority.
pub(crate) fn spawn_host(spec: &ProviderLaunchSpec, replay_bytes: usize) -> Result<RuntimeHandle> {
    match spec.transport {
        Transport::Pty => Ok(pty::spawn(spec, replay_bytes)?),
        Transport::Pipe => pipe::spawn(spec, replay_bytes),
    }
}

pub struct HostExecutor;
impl SessionRuntimeAdapter for HostExecutor {
    fn create<'a>(
        &'a self,
        spec: &'a ProviderLaunchSpec,
        replay_bytes: usize,
    ) -> Task<'a, RuntimeHandle> {
        Box::pin(create_session_runtime(spec, replay_bytes))
    }
}
impl Executor for HostExecutor {
    fn start<'a>(
        &'a self,
        record: &'a mut SessionRecord,
        launch: ProviderLaunchSpec,
        _replay: usize,
        activate: Activation<'a>,
    ) -> Task<'a, RuntimeHandle> {
        Box::pin(activate.host(record, launch))
    }
}
#[cfg(test)]
mod tests;
