//! Node SystemError details for the ordinary and worker preference journals.
use super::{Bindings, OrchestratorStore, Path, Result, StoreError, Value};
use nix::errno::Errno;

pub(crate) fn failure(error: StoreError, operation: &str, path: Option<&Path>) -> StoreError {
    let StoreError::Io(io) = &error else {
        return error;
    };
    let Some(raw) = io.raw_os_error() else {
        return error;
    };
    let errno = Errno::from_raw(raw);
    let (code, detail) = match errno {
        Errno::ENOENT => ("ENOENT", "no such file or directory"),
        Errno::ENOTDIR => ("ENOTDIR", "not a directory"),
        Errno::EISDIR => ("EISDIR", "illegal operation on a directory"),
        Errno::EACCES => ("EACCES", "permission denied"),
        Errno::EPERM => ("EPERM", "operation not permitted"),
        Errno::EEXIST => ("EEXIST", "file already exists"),
        Errno::EROFS => ("EROFS", "read-only file system"),
        Errno::ENOSPC => ("ENOSPC", "no space left on device"),
        Errno::EFBIG => ("EFBIG", "file too large"),
        Errno::EMFILE => ("EMFILE", "too many open files"),
        Errno::ENFILE => ("ENFILE", "file table overflow"),
        Errno::ENAMETOOLONG => ("ENAMETOOLONG", "name too long"),
        Errno::ELOOP => ("ELOOP", "too many symbolic links encountered"),
        Errno::EIO => ("EIO", "i/o error"),
        Errno::EINVAL => ("EINVAL", "invalid argument"),
        Errno::EBADF => ("EBADF", "bad file descriptor"),
        Errno::EBUSY => ("EBUSY", "resource busy or locked"),
        Errno::ENOMEM => ("ENOMEM", "not enough memory"),
        Errno::ENXIO => ("ENXIO", "no such device or address"),
        Errno::ENODEV => ("ENODEV", "no such device"),
        Errno::EAGAIN => ("EAGAIN", "resource temporarily unavailable"),
        _ => return error,
    };
    let mut message = format!("{code}: {detail}, {operation}");
    if let Some(path) = path {
        message.push_str(&format!(" '{}'", path.display()));
    }
    StoreError::diagnostic(code, message, None)
}

pub(crate) fn open(error: StoreError, path: &Path) -> StoreError {
    if matches!(&error, StoreError::Io(io) if io.kind() == std::io::ErrorKind::AlreadyExists) {
        failure(error, "mkdir", path.parent())
    } else {
        failure(error, "open", Some(path))
    }
}

impl OrchestratorStore {
    pub(super) fn read_ordinary<T>(&mut self, select: impl FnOnce(&Bindings) -> T) -> Result<T> {
        self.ordinary.read_selected(select).map_err(|error| {
            // A directory can open for reading. The descriptor read then
            // fails without a pathname in Node.
            if matches!(&error, StoreError::Io(io) if io.kind() == std::io::ErrorKind::IsADirectory)
            {
                failure(error, "read", None)
            } else {
                open(error, self.ordinary.path())
            }
        })
    }

    pub(super) fn append_ordinary(&mut self, row: &Value) -> Result<()> {
        self.ordinary
            .append(row, None)
            .map_err(|error| open(error, self.ordinary.path()))
    }
}
