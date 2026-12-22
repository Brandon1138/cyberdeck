use super::*;
use std::{
    net::Shutdown,
    os::{
        fd::OwnedFd,
        unix::{fs::FileTypeExt, process::CommandExt},
    },
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc as channel,
    },
    thread,
};

pub(crate) fn private_file(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o7777 != 0o600
        || meta.len() > max
    {
        return Err(invalid());
    }
    let mut data = Vec::new();
    file.take(max + 1).read_to_end(&mut data)?;
    if data.len() > max as usize {
        return Err(invalid());
    }
    Ok(data)
}

pub(crate) fn launch(
    root: &Path,
    socket: &Path,
    identity: Identity,
    spec: &ProviderLaunchSpec,
    replay: usize,
) -> Result<RuntimeHandle> {
    if spec.transport != Transport::Pty || replay > MAX_FRAME {
        return Err(held());
    }
    let init = Bootstrap {
        domain: Domain::new(root, socket)?,
        identity,
        replay,
        executable: spec.executable.clone(),
        args: spec.args.clone(),
        cwd: spec.cwd.clone(),
        env: spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    };
    #[cfg(test)]
    if paired::enabled(&init.domain.root) {
        return paired::start(init, spec);
    }
    let raw = serde_json::to_vec(&init).map_err(|_| held())?;
    let (mut pipe, child) = UnixStream::pair()?;
    pipe.set_read_timeout(Some(TIMEOUT))?;
    pipe.set_write_timeout(Some(TIMEOUT))?;
    let mut cmd = Command::new(std::env::current_exe()?);
    #[cfg(not(test))]
    cmd.arg("--resident-supervisor");
    #[cfg(test)]
    cmd.args([
        "--exact",
        "runtime::process::resident::tests::supervisor_child",
        "--ignored",
        "--nocapture",
    ]);
    cmd.env_clear()
        .current_dir(root)
        .stdin(Stdio::from(OwnedFd::from(child)))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches only the new child.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut helper = cmd.spawn()?;
    drop(cmd);
    let pid = helper.id();
    thread::spawn(move || {
        let _ = helper.wait();
    });
    send(&mut pipe, &raw)?;
    if receive(&mut pipe)? != b"ready" {
        return Err(held());
    }
    let manifest = Manifest::load(root, socket)?;
    if manifest.identity != init.identity || manifest.supervisor != pid {
        return Err(held());
    }
    manifest.attach(Action::Launch, None, replay)
}

impl Manifest {
    fn connect(&self) -> io::Result<UnixStream> {
        #[cfg(test)]
        if paired::enabled(&self.domain.root) {
            return paired::connect(self);
        }
        let stat = fs::symlink_metadata(&self.endpoint)?;
        if !stat.file_type().is_socket()
            || stat.uid() != self.domain.uid
            || stat.mode() & 0o777 != 0o600
        {
            return Err(invalid());
        }
        UnixStream::connect(&self.endpoint)
    }
    fn open(&self, action: Action, request: Option<Uuid>) -> io::Result<(UnixStream, Reply)> {
        let mut io = self.connect()?;
        if peer(&io) != Some(self.supervisor) {
            return Err(invalid());
        }
        io.set_read_timeout(Some(TIMEOUT))?;
        io.set_write_timeout(Some(TIMEOUT))?;
        let nonce = Uuid::new_v4();
        let mut manifest = self.clone();
        manifest.witness = Uuid::nil();
        let hello = Hello {
            manifest,
            nonce,
            action,
            request,
        };
        send(&mut io, &serde_json::to_vec(&hello)?)?;
        let reply: Reply = serde_json::from_slice(&receive(&mut io)?)?;
        if reply.nonce != nonce
            || reply.witness != self.witness
            || reply.owner.is_some_and(|p| p != std::process::id())
            || (reply.phase == Phase::Detached && reply.owner.is_some())
        {
            return Err(invalid());
        }
        Ok((io, reply))
    }

    pub(crate) fn probe(&self, action: Action, request: Option<Uuid>) -> Result<Phase> {
        let (_, reply) = self.open(action, request).map_err(|_| held())?;
        if reply.stream {
            return Err(held());
        }
        Ok(reply.phase)
    }
    pub(crate) fn attach(
        &self,
        action: Action,
        request: Option<Uuid>,
        replay: usize,
    ) -> Result<RuntimeHandle> {
        let (mut io, reply) = self.open(action, request).map_err(|_| held())?;
        if !reply.stream
            || reply.owner != Some(std::process::id())
            || reply.phase
                != if action == Action::Abort {
                    Phase::Aborted
                } else {
                    Phase::Attached
                }
        {
            return Err(held());
        }
        let prior = receive(&mut io)?;
        io.set_read_timeout(None)?;
        let mirror = Process::new(self.provider, replay, None);
        mirror.emit(RuntimeEvent::Output(Bytes::from(prior)));
        let (tx, rx) = channel::sync_channel::<Frame>(256);
        let (released, ack) = channel::sync_channel(1);
        let connected = Arc::new(AtomicBool::new(true));
        let link = Arc::new(Link {
            supervisor: self.supervisor,
            mirror: mirror.clone(),
            tx,
            connected: connected.clone(),
            ack: Mutex::new(ack),
            releasing: Mutex::new(false),
            socket: io.try_clone()?,
        });
        let mut writer = io.try_clone()?;
        thread::Builder::new()
            .name("strigoi-input".into())
            .spawn(move || {
                for Frame(tag, bytes, _permit) in rx {
                    if writer
                        .write_all(&[tag])
                        .and_then(|_| send(&mut writer, &bytes))
                        .is_err()
                    {
                        let _ = writer.shutdown(Shutdown::Both);
                        break;
                    }
                }
            })?;
        let runtime = tokio::runtime::Handle::current();
        thread::Builder::new()
            .name("strigoi-output".into())
            .spawn(move || {
                let _context = runtime.enter();
                let result = observe(&mut io, &mirror);
                connected.store(false, Ordering::Release);
                match result {
                    Ok(Some(exit)) => mirror.emit(RuntimeEvent::Exit(exit)),
                    Ok(None) => {
                        let _ = released.send(());
                    }
                    // A failed link is not evidence that the provider exited.
                    Err(_) => mirror.emit(RuntimeEvent::Failed(held())),
                }
            })?;
        Ok(link)
    }
}
fn observe(io: &mut UnixStream, mirror: &Process) -> io::Result<Option<ProcessExit>> {
    loop {
        let mut tag = [0];
        io.read_exact(&mut tag)?;
        match tag[0] {
            OUTPUT => mirror.emit(RuntimeEvent::Output(Bytes::from(receive(io)?))),
            RELEASED => return Ok(None),
            EXIT => {
                let mut code = [0; 4];
                let mut signal = [0; 4];
                io.read_exact(&mut code)?;
                io.read_exact(&mut signal)?;
                let signal = i32::from_be_bytes(signal);
                return Ok(Some(ProcessExit {
                    exit_code: i32::from_be_bytes(code),
                    signal: (signal >= 0).then_some(signal),
                }));
            }
            _ => return Err(invalid()),
        }
    }
}

struct Frame(u8, Bytes, Option<OwnedSemaphorePermit>);
struct Link {
    supervisor: u32,
    mirror: Arc<Process>,
    tx: channel::SyncSender<Frame>,
    connected: Arc<AtomicBool>,
    ack: Mutex<channel::Receiver<()>>,
    releasing: Mutex<bool>,
    socket: UnixStream,
}
impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}
impl Link {
    fn enqueue(&self, tag: u8, bytes: Bytes) -> Result<()> {
        let mut releasing = self.releasing.lock();
        if *releasing || !self.connected() {
            return Err(closed());
        }
        let full = || RegistryError::new("SESSION_BUSY", "Session input buffer is full");
        let permit = if tag == INPUT {
            Some(
                self.mirror
                    .budget
                    .clone()
                    .try_acquire_many_owned(bytes.len().try_into().map_err(|_| full())?)
                    .map_err(|_| full())?,
            )
        } else {
            None
        };
        self.tx
            .try_send(Frame(tag, bytes, permit))
            .map_err(|_| full())?;
        *releasing = tag == RELEASE;
        Ok(())
    }
}
impl ProviderSessionTerminal for Link {
    fn snapshot(&self) -> Bytes {
        self.mirror.snapshot()
    }
    fn write(&self, data: Bytes) -> Result<()> {
        self.enqueue(INPUT, data)
    }
}
impl SessionRuntime for Link {
    fn pid(&self) -> u32 {
        self.mirror.pid()
    }
    fn recovery_process_group(&self) -> Option<u32> {
        Some(self.pid())
    }
    fn resident_supervisor(&self) -> Option<u32> {
        Some(self.supervisor)
    }
    fn connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }
    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.enqueue(
            SIZE,
            Bytes::from([cols.to_be_bytes(), rows.to_be_bytes()].concat()),
        )
    }
    fn kill(&self, signal: Option<Signal>) -> Result<()> {
        self.enqueue(
            SIGNAL,
            Bytes::from(vec![signal.unwrap_or(Signal::SIGHUP) as u8]),
        )
    }
    fn subscribe(&self, sink: Sink) -> (Bytes, Subscription) {
        self.mirror.subscribe(sink)
    }
    fn release_resident(&self, request: Uuid) -> Result<()> {
        self.enqueue(RELEASE, Bytes::copy_from_slice(request.as_bytes()))?;
        self.ack.lock().recv_timeout(TIMEOUT).map_err(|_| held())
    }
}
