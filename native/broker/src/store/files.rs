//! Private state and cross-process writer exclusion. Call on a blocking
//! thread. SQLite must be the sole owner of descriptors for the lock inode.
use super::{Result, StoreError};
use rusqlite::{Connection, ErrorCode};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(crate) fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}
fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}
pub fn ensure_private_directory(directory: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    fs::set_permissions(directory, Permissions::from_mode(0o700))?;
    Ok(())
}
pub fn open_private_append_file(path: &Path) -> Result<File> {
    ensure_private_directory(parent(path))?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    if file.metadata()?.permissions().mode() & 0o7777 != 0o600 {
        file.set_permissions(Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

pub fn sync_private_file(path: &Path) -> Result<()> {
    sync_and_close(File::open(path)?)?;
    sync_and_close(File::open(parent(path))?)?;
    Ok(())
}

// Drop would silently discard a delayed I/O error. Close is part of the
// acknowledgement boundary (and must precede rename or cache publication).
pub(crate) fn close(file: File) -> Result<()> {
    nix::unistd::close(file).map_err(io::Error::from)?;
    Ok(())
}
pub(crate) fn sync_and_close(file: File) -> Result<()> {
    file.sync_all()?;
    close(file)
}

pub fn write_atomic_private_file(path: &Path, body: impl AsRef<[u8]>) -> Result<()> {
    write_atomic_private_body(path, |out| Ok(out.write_all(body.as_ref())?), || Ok(()))
}

/// The publication guard runs after syncing and closing the replacement but
/// before rename. Never delete a temporary owned by somebody else.
pub fn write_atomic_private_body(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<()>,
    before_rename: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let dir = parent(path);
    ensure_private_directory(dir)?;
    let mut pending = path.as_os_str().to_owned();
    pending.push(format!(".{}.pending", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&pending)?;
    let result = (|| {
        write(&mut file)?;
        sync_and_close(file)?;
        before_rename()?;
        fs::rename(&pending, path)?;
        sync_and_close(File::open(dir)?)?;
        Ok(())
    })();
    optional(fs::remove_file(pending))?;
    result
}

pub fn try_acquire_file_lock(path: &Path) -> Result<Option<Connection>> {
    ensure_private_directory(parent(path))?;
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::ZERO)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    match db.execute_batch("BEGIN IMMEDIATE") {
        Ok(()) => Ok(Some(db)),
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

pub fn with_journal_exclusivity<T>(
    path: &Path,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock.sqlite");
    let start = Instant::now();
    loop {
        if let Some(_guard) = try_acquire_file_lock(Path::new(&lock))? {
            return operation();
        }
        if start.elapsed() >= Duration::from_secs(120) {
            return Err(StoreError::LockTimeout(path.to_owned()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
