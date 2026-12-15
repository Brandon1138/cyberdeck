//! Atomic private-file replacement for activity.pin. Unlike other startup
//! writes its operation, paths and libuv diagnostic cross the RPC boundary.
use super::{Result, StoreError, files};
use nix::errno::Errno;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use uuid::Uuid;

fn diagnostic(error: io::Error, op: &str, paths: &[&Path]) -> StoreError {
    let Some(n) = error.raw_os_error() else {
        return error.into();
    };
    // Node 24 util.getSystemErrorMap(), for private file operations.
    let (code, description) = match Errno::from_raw(n) {
        Errno::EACCES => ("EACCES", "permission denied"),
        Errno::EAGAIN => ("EAGAIN", "resource temporarily unavailable"),
        Errno::EBADF => ("EBADF", "bad file descriptor"),
        Errno::EBUSY => ("EBUSY", "resource busy or locked"),
        Errno::EEXIST => ("EEXIST", "file already exists"),
        Errno::EFAULT => ("EFAULT", "bad address in system call argument"),
        Errno::EFBIG => ("EFBIG", "file too large"),
        Errno::EINTR => ("EINTR", "interrupted system call"),
        Errno::EINVAL => ("EINVAL", "invalid argument"),
        Errno::EIO => ("EIO", "i/o error"),
        Errno::EISDIR => ("EISDIR", "illegal operation on a directory"),
        Errno::ELOOP => ("ELOOP", "too many symbolic links encountered"),
        Errno::EMFILE => ("EMFILE", "too many open files"),
        Errno::EMLINK => ("EMLINK", "too many links"),
        Errno::ENAMETOOLONG => ("ENAMETOOLONG", "name too long"),
        Errno::ENFILE => ("ENFILE", "file table overflow"),
        Errno::ENODEV => ("ENODEV", "no such device"),
        Errno::ENOENT => ("ENOENT", "no such file or directory"),
        Errno::ENOMEM => ("ENOMEM", "not enough memory"),
        Errno::ENOSPC => ("ENOSPC", "no space left on device"),
        Errno::ENOSYS => ("ENOSYS", "function not implemented"),
        Errno::ENOTDIR => ("ENOTDIR", "not a directory"),
        Errno::ENOTEMPTY => ("ENOTEMPTY", "directory not empty"),
        Errno::ENOTSUP => ("ENOTSUP", "operation not supported on socket"),
        Errno::ENXIO => ("ENXIO", "no such device or address"),
        Errno::EOVERFLOW => ("EOVERFLOW", "value too large for defined data type"),
        Errno::EPERM => ("EPERM", "operation not permitted"),
        Errno::EROFS => ("EROFS", "read-only file system"),
        Errno::ETIMEDOUT => ("ETIMEDOUT", "connection timed out"),
        Errno::ETXTBSY => ("ETXTBSY", "text file is busy"),
        Errno::EXDEV => ("EXDEV", "cross-device link not permitted"),
        _ => return error.into(),
    };
    let mut message = format!("{code}: {description}, {op}");
    for (i, path) in paths.iter().enumerate() {
        if i != 0 {
            message.push_str(" ->");
        }
        message.push_str(&format!(" '{}'", path.display()));
    }
    StoreError::diagnostic(code, message, None)
}

fn finish(file: File, write: io::Result<()>) -> Result<()> {
    let result = write
        .map_err(|e| diagnostic(e, "write", &[]))
        .and_then(|_| file.sync_all().map_err(|e| diagnostic(e, "fsync", &[])));
    // FileHandle.close runs in finally, even after a write or sync failure.
    files::close(file).map_err(|e| match e {
        StoreError::Io(e) => diagnostic(e, "close", &[]),
        other => other,
    })?;
    result
}

pub(super) fn replace(directory: &Path, body: &str) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|e| diagnostic(e, "mkdir", &[directory]))?;
    fs::set_permissions(directory, Permissions::from_mode(0o700))
        .map_err(|e| diagnostic(e, "chmod", &[directory]))?;
    let path = directory.join("activity-pins.json");
    let pending = directory.join(format!("activity-pins.json.{}.pending", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&pending)
        .map_err(|e| diagnostic(e, "open", &[&pending]))?;
    let result = (|| {
        let written = file.write_all(body.as_bytes());
        finish(file, written)?;
        fs::rename(&pending, &path).map_err(|e| diagnostic(e, "rename", &[&pending, &path]))?;
        let parent = File::open(directory).map_err(|e| diagnostic(e, "open", &[directory]))?;
        finish(parent, Ok(()))
    })();
    files::optional(fs::remove_file(&pending)).map_err(|e| diagnostic(e, "unlink", &[&pending]))?;
    result
}
