//! Strigoi's private host transport. Only the supervisor ever owns the PTY
//! master or waits on/signals the provider. A broker owns a revocable stream.
//! No launch arguments, environment or capability cross the public RPC.
mod client;
mod server;
pub(crate) use client::{launch, private_file};
pub use server::run;

use super::*;
use nix::unistd::geteuid;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

fn paired_fixture(_root: &Path) -> bool {
    #[cfg(test)]
    {
        paired::enabled(_root)
    }
    #[cfg(not(test))]
    {
        false
    }
}

const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_FRAME: usize = 16 * 1024 * 1024;
const MANIFEST: &str = "strigoi-supervisor.json";
const LOCK: &str = "strigoi-supervisor.lock";
const INPUT: u8 = 1;
const SIZE: u8 = 2;
const SIGNAL: u8 = 3;
const RELEASE: u8 = 4;
const OUTPUT: u8 = 5;
const EXIT: u8 = 6;
const RELEASED: u8 = 7;

fn held() -> RegistryError {
    RegistryError::new(
        "STRIGOI_SUPERVISOR_UNVERIFIED",
        "Independent resident ownership is unverified",
    )
}
fn invalid() -> io::Error {
    io::Error::other("Unverified resident transport")
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
    pub session: Uuid,
    pub incarnation: u64,
    pub generation: u64,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Domain {
    uid: u32,
    root: PathBuf,
    dev: u64,
    ino: u64,
    broker_socket: PathBuf,
}
impl Domain {
    fn new(root: &Path, socket: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let meta = fs::metadata(&root)?;
        let uid = geteuid().as_raw();
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
            return Err(invalid());
        }
        Ok(Self {
            uid,
            root,
            dev: meta.dev(),
            ino: meta.ino(),
            broker_socket: std::path::absolute(socket)?,
        })
    }
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    domain: Domain,
    pub identity: Identity,
    endpoint: PathBuf,
    token: Uuid,
    // This half of the private capability is never sent in Hello. A
    // replacement endpoint must prove knowledge of it before we adopt.
    witness: Uuid,
    pub supervisor: u32,
    pub provider: u32,
}
impl Manifest {
    pub(crate) fn path(root: &Path) -> PathBuf {
        root.join(MANIFEST)
    }
    pub(crate) fn load(root: &Path, socket: &Path) -> Result<Self> {
        let data = private_file(&Self::path(root), 32 * 1024).map_err(|_| held())?;
        let m: Self = serde_json::from_slice(&data).map_err(|_| held())?;
        if m.domain != Domain::new(root, socket).map_err(|_| held())?
            || m.identity.incarnation == 0
            || m.identity.generation == 0
            || m.supervisor <= 1
            || m.provider <= 1
            || m.supervisor == m.provider
            || (m.supervisor == std::process::id() && !paired_fixture(&m.domain.root))
            || m.provider == std::process::id()
            || !m.endpoint.is_absolute()
            || m.token.is_nil()
            || m.witness.is_nil()
        {
            return Err(held());
        }
        Ok(m)
    }
}

// Bootstrap travels only over an inherited socketpair. The helper is
// exec'd with an empty environment. Only the final PTY child gets this spec.
#[derive(Serialize, Deserialize)]
struct Bootstrap {
    domain: Domain,
    identity: Identity,
    replay: usize,
    executable: String,
    args: Vec<String>,
    cwd: PathBuf,
    env: Vec<(String, String)>,
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Action {
    Launch,
    Check,
    Prepare,
    Status,
    Adopt,
    Abort,
    Stop,
}
#[derive(Serialize, Deserialize)]
struct Hello {
    manifest: Manifest,
    nonce: Uuid,
    action: Action,
    request: Option<Uuid>,
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Phase {
    Detached,
    Attached,
    Aborted,
    Stopping,
}
#[derive(Serialize, Deserialize)]
struct Reply {
    nonce: Uuid,
    witness: Uuid,
    phase: Phase,
    owner: Option<u32>,
    // A replay follows iff this connection was granted ownership.
    stream: bool,
}

fn send(stream: &mut UnixStream, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(invalid());
    }
    stream.write_all(&(data.len() as u32).to_be_bytes())?;
    stream.write_all(data)
}
fn receive(stream: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if len > MAX_FRAME {
        return Err(invalid());
    }
    let mut data = vec![0; len];
    stream.read_exact(&mut data)?;
    Ok(data)
}

// Kernel credentials are sampled on the actual accepted/connected descriptor.
// A path, caller-supplied PID or approval quote is never proof of identity.
pub(crate) fn peer(socket: &impl AsRawFd) -> Option<u32> {
    let fd = socket.as_raw_fd();
    #[cfg(target_os = "macos")]
    {
        let (mut uid, mut gid, mut pid) = (0, 0, 0i32);
        let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
        // SAFETY: fd is borrowed, all output buffers are valid for these calls.
        let ok = unsafe {
            libc::getpeereid(fd, &mut uid, &mut gid) == 0
                && libc::getsockopt(
                    fd,
                    libc::SOL_LOCAL,
                    libc::LOCAL_PEERPID,
                    (&mut pid as *mut i32).cast(),
                    &mut len,
                ) == 0
        };
        (ok && len == 4 && uid == geteuid().as_raw() && pid > 1).then_some(pid as u32)
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
        // SAFETY: fd is borrowed and cred has the exact size supplied to the kernel.
        let ok = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            ) == 0
        };
        (ok && len as usize == std::mem::size_of_val(&cred)
            && cred.uid == geteuid().as_raw()
            && cred.pid > 1)
            .then_some(cred.pid as u32)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = fd;
        None
    }
}

#[cfg(test)]
pub(crate) mod paired;
#[cfg(test)]
mod tests;
