use crate::BrokerError;
use std::fs::{self, Metadata, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{Duration, timeout};

pub(super) struct SocketPath {
    path: PathBuf,
    device: u64,
    inode: u64,
    armed: bool,
}

impl SocketPath {
    pub(super) async fn bind(path: &Path) -> Result<(UnixListener, Self), BrokerError> {
        prepare(path).await?;
        // As in node:net, inherit the launcher's umask and chmod after listen.
        let listener = UnixListener::bind(path)?;
        let mut owned = Self::inspect(path)?;
        owned.armed = true;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok((listener, owned))
    }

    fn inspect(path: &Path) -> Result<Self, BrokerError> {
        let stat = fs::symlink_metadata(path)?;
        if !stat.file_type().is_socket() {
            return Err(BrokerError::NotSocket(path.to_owned()));
        }
        Ok(Self {
            path: path.to_owned(),
            device: stat.dev(),
            inode: stat.ino(),
            armed: false,
        })
    }

    fn matches(&self, current: &Metadata) -> bool {
        current.file_type().is_socket()
            && self.device == current.dev()
            && self.inode == current.ino()
    }

    pub(super) fn unlink(&mut self) -> io::Result<()> {
        self.armed = false;
        match fs::symlink_metadata(&self.path) {
            Ok(stat) if self.matches(&stat) => fs::remove_file(&self.path),
            Ok(_) => Ok(()), // A replacement belongs to someone else.
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.unlink();
        }
    }
}

async fn prepare(path: &Path) -> Result<(), BrokerError> {
    let mut existing = match SocketPath::inspect(path) {
        Err(BrokerError::Io(error)) if error.kind() == ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    match timeout(Duration::from_millis(500), UnixStream::connect(path)).await {
        Ok(Ok(_)) => Err(BrokerError::AlreadyListening),
        Ok(Err(error))
            if matches!(
                error.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::NotFound
            ) =>
        {
            existing.unlink()?;
            Ok(())
        }
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(BrokerError::ProbeTimeout(path.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn refuses_files_and_symlinks_without_following_them() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        let link = temp.path().join("link");
        fs::write(&file, "keep").unwrap();
        symlink(&file, &link).unwrap();
        for path in [&file, &link] {
            assert!(
                matches!(SocketPath::inspect(path), Err(BrokerError::NotSocket(p)) if &p == path)
            );
        }
        assert_eq!(fs::read_to_string(link).unwrap(), "keep");
    }
}
