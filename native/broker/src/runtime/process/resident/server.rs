use super::*;
use std::{
    collections::HashSet,
    os::{
        fd::AsFd,
        unix::fs::{DirBuilderExt, PermissionsExt},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream as Socket},
    time::{sleep, timeout},
};

struct Ownership {
    initial: Option<u32>,
    owner: Option<u32>,
    request: Option<Uuid>,
    phase: Phase,
    used: HashSet<Uuid>,
}
pub(super) struct Supervisor {
    manifest: Manifest,
    process: Arc<Process>,
    state: Mutex<Ownership>,
    registration: Mutex<Option<fs::File>>,
}
/// Only one lease can exist. Even a failed welcome or interrupted replay
/// releases it. The original operation stays claimable after a broken stream.
struct Lease(Arc<Supervisor>);
impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.owner = None;
        if state.phase != Phase::Stopping {
            state.phase = Phase::Detached;
        }
    }
}
impl Ownership {
    fn reserve(&mut self, request: Uuid) -> io::Result<()> {
        if self.phase == Phase::Stopping || !self.used.insert(request) {
            return Err(invalid());
        }
        self.request = Some(request);
        Ok(())
    }
}
impl Supervisor {
    #[cfg(test)]
    pub(super) fn kill_fixture(&self) {
        let _ = self.process.kill(Some(Signal::SIGKILL));
    }
    pub(super) fn new(
        manifest: Manifest,
        process: Arc<Process>,
        initial: u32,
        registration: Option<fs::File>,
    ) -> Arc<Self> {
        Arc::new(Self {
            manifest,
            process,
            registration: Mutex::new(registration),
            state: Mutex::new(Ownership {
                initial: Some(initial),
                owner: None,
                request: None,
                phase: Phase::Detached,
                used: Default::default(),
            }),
        })
    }
    // A replacement registry treats any manifest as a maintenance fence.
    // Unlink under the launch lock before publishing exit. The final cleanup
    // must never remove a successor's manifest after releasing that lock.
    fn unregister(&self) -> io::Result<()> {
        let mut lock = self.registration.lock();
        if lock.is_some() {
            fs::remove_file(Manifest::path(&self.manifest.domain.root))?;
            lock.take();
        }
        Ok(())
    }
    fn authorize(self: &Arc<Self>, pid: u32, hello: Hello) -> io::Result<(Reply, Option<Lease>)> {
        let mut expected = self.manifest.clone();
        expected.witness = Uuid::nil();
        if hello.manifest != expected {
            return Err(invalid());
        }
        let mut state = self.state.lock();
        let process = &self.process;
        // The helper is the waiting parent, so alive is fenced against PID
        // reuse. Require the PTY and input task too, even for status retries.
        if !*process.alive.lock()
            || process.tty.as_ref().is_none_or(|t| !t.open())
            || process.tx.as_ref().is_none_or(|tx| tx.is_closed())
        {
            return Err(invalid());
        }
        let mut grant = false;
        match hello.action {
            Action::Stop => {
                if state.owner.is_some_and(|p| p != pid) {
                    return Err(invalid());
                }
                state.phase = Phase::Stopping;
                process.kill(Some(Signal::SIGTERM)).map_err(|_| invalid())?;
            }
            Action::Launch if state.initial == Some(pid) && state.phase != Phase::Stopping => {
                state.initial = None;
                state.phase = Phase::Attached;
                grant = true;
            }
            _ if state.initial.is_some() || state.phase == Phase::Stopping => return Err(invalid()),
            Action::Check
                if state.owner == Some(pid)
                    && hello.request.is_some_and(|id| !state.used.contains(&id)) => {}
            // Recover an orphaned stream after an unexpected broker exit.
            // A prepared operation cannot be superseded by a different ID.
            Action::Prepare if state.owner.is_none() && state.request.is_none() => {
                state.reserve(hello.request.ok_or_else(invalid)?)?;
            }
            _ if hello.request.is_none() || hello.request != state.request => return Err(invalid()),
            Action::Status | Action::Prepare => {}
            Action::Adopt | Action::Abort if state.owner.is_none() => {
                state.phase = if hello.action == Action::Abort {
                    Phase::Aborted
                } else {
                    Phase::Attached
                };
                grant = true;
            }
            _ => return Err(invalid()),
        }
        if grant {
            state.owner = Some(pid);
        }
        let reply = Reply {
            nonce: hello.nonce,
            witness: self.manifest.witness,
            phase: state.phase,
            owner: state.owner,
            stream: grant,
        };
        Ok((reply, grant.then(|| Lease(self.clone()))))
    }
}

async fn read_frame(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    limit: usize,
) -> io::Result<Vec<u8>> {
    let len = reader.read_u32().await? as usize;
    if len > limit {
        return Err(invalid());
    }
    let mut data = vec![0; len];
    reader.read_exact(&mut data).await?;
    Ok(data)
}
async fn frame(writer: &mut (impl tokio::io::AsyncWrite + Unpin), data: &[u8]) -> io::Result<()> {
    writer.write_u32(data.len() as u32).await?;
    writer.write_all(data).await
}

pub(super) async fn serve(supervisor: Arc<Supervisor>, mut io: Socket) -> io::Result<()> {
    let pid = peer(&io).ok_or_else(invalid)?;
    let raw = timeout(TIMEOUT, read_frame(&mut io, 64 * 1024)).await??;
    let (reply, lease) = supervisor.authorize(pid, serde_json::from_slice(&raw)?)?;
    timeout(TIMEOUT, frame(&mut io, &serde_json::to_vec(&reply)?)).await??;
    let Some(_lease) = lease else { return Ok(()) };
    let process = &supervisor.process;
    let (tx, mut rx) = mpsc::channel(256);
    let cancel = tokio_util::sync::CancellationToken::new();
    let lag = cancel.clone();
    let (prior, _guard) = process.subscribe(Arc::new(move |event| {
        // Keep draining the master even if the broker stalls. Revoke a
        // lagging stream instead of silently dropping a chunk from it.
        if tx.try_send(event).is_err() {
            lag.cancel();
        }
    }));
    timeout(TIMEOUT, frame(&mut io, &prior)).await??;
    let (mut reader, mut writer) = io.split();
    let input = async {
        loop {
            let tag = reader.read_u8().await?;
            let data = read_frame(&mut reader, MAX_FRAME).await?;
            let mut state = supervisor.state.lock();
            if state.phase == Phase::Stopping && tag != SIGNAL {
                return Err(invalid());
            }
            match tag {
                INPUT => process.write(Bytes::from(data)).map_err(|_| invalid())?,
                SIZE if data.len() == 4 => process
                    .resize(
                        u16::from_be_bytes([data[0], data[1]]),
                        u16::from_be_bytes([data[2], data[3]]),
                    )
                    .map_err(|_| invalid())?,
                SIGNAL if data.len() == 1 => {
                    let signal = Signal::try_from(data[0] as i32).map_err(|_| invalid())?;
                    process.kill(Some(signal)).map_err(|_| invalid())?;
                    if matches!(signal, Signal::SIGTERM | Signal::SIGHUP | Signal::SIGKILL) {
                        state.phase = Phase::Stopping;
                    }
                }
                RELEASE => {
                    let request = Uuid::from_slice(&data).map_err(|_| invalid())?;
                    state.reserve(request)?;
                    return Ok(());
                }
                _ => return Err(invalid()),
            }
        }
    };
    tokio::pin!(input);
    loop {
        tokio::select! {
            _=cancel.cancelled()=>return Err(invalid()),
            outcome=&mut input=>{
                outcome?;
                // Never acknowledge surrender until all authority has gone.
                drop(_lease);
                writer.write_u8(RELEASED).await?;
                return Ok(());
            }
            event=rx.recv()=>{
                let Some(event)=event else {return Err(invalid())};
                let write=async {
                    match event {
                        RuntimeEvent::Output(bytes)=>{
                            writer.write_u8(OUTPUT).await?;
                            frame(&mut writer,&bytes).await?;
                            Ok(false)
                        }
                        RuntimeEvent::Exit(exit)=>{
                            supervisor.unregister()?;
                            writer.write_u8(EXIT).await?;
                            writer.write_i32(exit.exit_code).await?;
                            writer.write_i32(exit.signal.unwrap_or(-1)).await?;
                            Ok(true)
                        }
                        RuntimeEvent::Failed(_)=>Err(invalid()),
                    }
                };
                if timeout(TIMEOUT,write).await?? {return Ok(());}
            }
        }
    }
}

struct Endpoint(PathBuf);
impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("pty"));
        let _ = fs::remove_dir(&self.0);
    }
}
/// Private entry point of the same installed executable. Never starts a
/// broker, replays a user journal, discovers a provider or inherits its env.
pub async fn run() -> anyhow::Result<()> {
    let mut pipe = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    pipe.set_read_timeout(Some(TIMEOUT))?;
    let init: Bootstrap = serde_json::from_slice(&receive(&mut pipe)?)?;
    let root = &init.domain.root;
    if Domain::new(root, &init.domain.broker_socket)? != init.domain || init.replay > MAX_FRAME {
        return Err(invalid().into());
    }
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join(LOCK))?;
    lock.try_lock()?;
    // The short private directory avoids sockaddr_un truncation on macOS.
    let directory = PathBuf::from("/tmp").join(format!("cd-resident-{}", Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&directory)?;
    let directory = Endpoint(directory);
    let endpoint = directory.0.join("pty");
    let listener = UnixListener::bind(&endpoint)?;
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600))?;
    let spec = ProviderLaunchSpec {
        executable: init.executable,
        args: init.args,
        cwd: init.cwd,
        env: init.env.into_iter().collect(),
        ..Default::default()
    };
    let process = pty::spawn(&spec, init.replay)?;
    drop(spec);
    let manifest = Manifest {
        domain: init.domain,
        identity: init.identity,
        endpoint,
        token: Uuid::new_v4(),
        witness: Uuid::new_v4(),
        supervisor: std::process::id(),
        provider: process.pid(),
    };
    let path = Manifest::path(&manifest.domain.root);
    let supervisor = Supervisor::new(
        manifest,
        process.clone(),
        nix::unistd::getppid().as_raw() as u32,
        Some(lock),
    );
    let launched = async {
        crate::store::files::write_atomic_private_file(
            &path,
            serde_json::to_vec(&supervisor.manifest)?,
        )?;
        send(&mut pipe, b"ready")?;
        let start = std::time::Instant::now();
        let mut exited = None;
        loop {
            if supervisor.state.lock().initial.is_some() && start.elapsed() > TIMEOUT * 2 {
                return Err(invalid().into());
            }
            if process.stream.lock().exit.is_some() {
                let at = exited.get_or_insert_with(std::time::Instant::now);
                if supervisor.state.lock().owner.is_none() || at.elapsed() > TIMEOUT {
                    break;
                }
            }
            tokio::select! {
                socket=listener.accept()=>{
                    let Ok((io,_))=socket else {
                        // Transient accept failure cannot retire a conversation.
                        sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    let owner=supervisor.clone();
                    tokio::spawn(async move {let _=serve(owner,io).await;});
                }
                _=sleep(Duration::from_millis(40))=>{}
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if launched.is_err() {
        let _ = process.kill(Some(Signal::SIGKILL));
    }
    launched.and(supervisor.unregister().map_err(Into::into))
}
