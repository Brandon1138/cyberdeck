use super::*;
use bytes::BytesMut;
use nix::{
    fcntl::{FcntlArg, FdFlag, OFlag, fcntl},
    pty::{Winsize, openpty},
    unistd,
};
use std::{
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::Stdio,
    sync::Weak,
    time::Duration,
};
use tokio::io::unix::AsyncFd;

type Master = AsyncFd<OwnedFd>;
const DRAIN_MS: u64 = 200; // unixTerminal.js DESTROY_SOCKET_TIMEOUT_MS
pub(super) struct Terminal(Weak<Master>);
impl Terminal {
    pub(super) fn open(&self) -> bool {
        self.0.strong_count() > 0
    }
    pub(super) fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let master = self.0.upgrade().ok_or_else(closed)?;
        let size = window(cols, rows);
        // SAFETY: master owns the open descriptor and size is a live winsize for this call.
        if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
}
fn window(cols: u16, rows: u16) -> Winsize {
    Winsize {
        ws_col: cols,
        ws_row: rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}
fn cloexec(fd: &OwnedFd) -> io::Result<()> {
    fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    Ok(())
}
pub(super) fn spawn(spec: &ProviderLaunchSpec, capacity: usize) -> Result<Arc<Process>> {
    let pty = openpty(Some(&window(80, 24)), None).map_err(io::Error::from)?;
    cloexec(&pty.master)?;
    cloexec(&pty.slave)?;
    fcntl(&pty.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(io::Error::from)?;
    // SAFETY: OwnedFd exclusively owns the nonblocking master and its raw fd
    // remains valid and unchanged for the full lifetime of the registration.
    let fd = Arc::new(unsafe { AsyncFd::register(pty.master) }.map_err(io::Error::from)?);
    let mut cmd = command(spec);
    cmd.env("TERM", "xterm-256color")
        .env("PWD", &spec.cwd)
        .stdin(Stdio::from(pty.slave.try_clone()?))
        .stdout(Stdio::from(pty.slave.try_clone()?))
        .stderr(Stdio::from(pty.slave));
    // SAFETY: runs after dup2 in the child, only async-signal-safe syscalls.
    // stdin refers to the slave. Acquire it as the new session's controlling tty.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = tokio::process::Command::from(cmd).spawn()?;
    let (tx, rx) = mpsc::channel(256);
    let process = Process::new(
        child.id().ok_or_else(closed)?,
        capacity,
        Some((Terminal(Arc::downgrade(&fd)), tx)),
    );
    let owner = process.clone();
    tokio::spawn(async move {
        let io = async {
            let read = read_loop(&fd, &owner);
            let write = write_loop(&fd, rx);
            tokio::pin!(read);
            tokio::select! {
                _=&mut read=>{},
                outcome=write=>{
                    if let Err(e)=outcome {owner.emit(RuntimeEvent::Failed(e.into()));}
                    read.await;
                }
            }
        };
        let status = {
            tokio::pin!(io);
            let wait = owner.wait(&mut child);
            tokio::pin!(wait);
            tokio::select! {
                _=&mut io=>wait.await,
                status=&mut wait=>{
                    let _=tokio::time::timeout(Duration::from_millis(DRAIN_MS),io).await;
                    status
                }
            }
        };
        drop(fd);
        let exit = status
            .map(|s| ProcessExit {
                exit_code: s.code().unwrap_or(0),
                signal: Some(s.signal().unwrap_or(0)),
            })
            .unwrap_or(ProcessExit {
                exit_code: 1,
                signal: None,
            });
        owner.emit(RuntimeEvent::Exit(exit));
    });
    Ok(process)
}

// node-pty decodes a stream. A bad byte before an incomplete final character
// must not make us emit a replacement for the *next* callback's character.
pub(super) fn decode(mut buf: BytesMut, carry: &mut BytesMut) -> Bytes {
    let mut offset = 0;
    let mut lossy = false;
    while let Err(error) = std::str::from_utf8(&buf[offset..]) {
        offset += error.valid_up_to();
        let Some(len) = error.error_len() else {
            carry.extend_from_slice(&buf[offset..]);
            buf.truncate(offset);
            break;
        };
        lossy = true;
        offset += len;
    }
    if lossy {
        Bytes::from(String::from_utf8_lossy(&buf).into_owned())
    } else {
        buf.freeze()
    }
}

async fn read_loop(fd: &Master, process: &Process) {
    let mut carry = BytesMut::new();
    loop {
        let Ok(mut ready) = fd.readable().await else {
            break;
        };
        let start = carry.len();
        let mut buf = BytesMut::zeroed(start + 16 * 1024);
        buf[..start].copy_from_slice(&carry);
        match ready.try_io(|inner| {
            unistd::read(inner.get_ref(), &mut buf[start..]).map_err(io::Error::from)
        }) {
            Err(_) => continue,
            Ok(Ok(0)) => break,
            Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(Err(e)) => {
                if e.raw_os_error() != Some(libc::EIO) {
                    process.emit(RuntimeEvent::Failed(e.into()))
                }
                break;
            }
            Ok(Ok(n)) => {
                buf.truncate(start + n);
                carry.clear();
                let chunk = decode(buf, &mut carry);
                if !chunk.is_empty() {
                    process.emit(RuntimeEvent::Output(chunk))
                }
            }
        }
    }
    if !carry.is_empty() {
        process.emit(RuntimeEvent::Output(Bytes::from_static("�".as_bytes())))
    }
}

async fn write_loop(fd: &Master, mut rx: mpsc::Receiver<WriteFrame>) -> io::Result<()> {
    while let Some((bytes, _permit)) = rx.recv().await {
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            let mut ready = fd.writable().await?;
            match ready
                .try_io(|inner| unistd::write(inner.get_ref(), rest).map_err(io::Error::from))
            {
                Err(_) => continue,
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(value) => rest = &rest[value?..],
            }
        }
    }
    Ok(())
}
