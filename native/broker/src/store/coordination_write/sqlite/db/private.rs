//! SQLite alone owns descriptors for the database inode. Opening it with
//! std::fs just to inspect its header and closing that fd would release the
//! process's POSIX locks, including locks on *other* SQLite connections.
use crate::store::{self, Result, StoreError, files, lines::Version, require};
use rusqlite::{Connection, OpenFlags, config::DbConfig};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

pub(super) fn changed() -> StoreError {
    StoreError::Changed("Coordination database changed during publication")
}

pub(super) fn stable(matches: bool) -> Result<()> {
    if matches { Ok(()) } else { Err(changed()) }
}

fn owned(m: &fs::Metadata, mode: u32) -> bool {
    m.mode() & 0o7777 == mode && m.uid() == nix::unistd::geteuid().as_raw()
}

pub(super) fn version(path: &Path) -> Result<Option<Version>> {
    let Some(m) = files::optional(fs::symlink_metadata(path))? else {
        return Ok(None);
    };
    stable(m.is_file() && m.nlink() == 1 && owned(&m, 0o600))?;
    Ok(Some(Version::from(m)))
}

pub(super) fn parent(path: &Path) -> Result<&Path> {
    let dir = path.parent().ok_or_else(store::corrupt)?;
    let m = fs::symlink_metadata(dir)?;
    stable(m.is_dir() && owned(&m, 0o700))?;
    Ok(dir)
}

fn sidecars(path: &Path, allow_journal: bool) -> Result<bool> {
    let exists = |suffix: &str| {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        version(Path::new(&name)).map(|v| v.is_some())
    };
    let journal = exists("-journal")?;
    stable((allow_journal || !journal) && !exists("-wal")? && !exists("-shm")?)?;
    Ok(journal)
}

pub(super) fn stamp(path: &Path, allow_journal: bool) -> Result<Version> {
    parent(path)?;
    sidecars(path, allow_journal)?;
    version(path)?.ok_or_else(changed)
}

pub(super) fn same_file(before: Version, after: Version) -> Result<()> {
    stable(before.dev == after.dev && before.ino == after.ino)
}

pub(super) fn create(path: &Path) -> Result<Version> {
    let dir = parent(path)?;
    sidecars(path, false)?;
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let before = Version::from(file.metadata()?);
    files::sync_and_close(file)?;
    files::sync_and_close(File::open(dir)?)?;
    stable(stamp(path, false)? == before)?;
    Ok(before)
}

pub(super) fn source(path: &Path) -> Result<Option<(File, Version)>> {
    let Some(before) = version(path)? else {
        return Ok(None);
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    stable(Version::from(file.metadata()?) == before)?;
    Ok(Some((file, before)))
}

pub(super) enum Access {
    Create,
    Writer(uuid::Uuid),
    Reader,
}

pub(super) fn connect(path: &Path, access: Access) -> Result<(Connection, Version)> {
    let reader = matches!(access, Access::Reader);
    let dir = parent(path)?;
    let journal = sidecars(path, matches!(access, Access::Writer(_)))?;
    let before = version(path)?.ok_or_else(changed)?;
    // Resolve private parent ancestors (e.g. /var on macOS). Never follow
    // the final component, interpret it as a URI, or use SQLite's CREATE.
    let target = dir
        .canonicalize()?
        .join(path.file_name().ok_or_else(store::corrupt)?);
    let flags = if reader {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let db = Connection::open_with_flags(target, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    stable(stamp(path, journal)? == before)?;
    db.busy_timeout(Duration::from_secs(5))?;
    require(db.is_readonly("main")? == reader)?;
    require(db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?)?;
    let recovery = if journal {
        let inspected = super::rollback::inspect(&db, path, before)?;
        stable(stamp(path, true)? == before)?;
        Some(inspected)
    } else {
        None
    };
    // Do not switch an existing WAL database to rollback mode. WAL is
    // unsupported for this format and the current bundled SQLite version.
    // SQLite can create sidecars from a WAL header even on a read-only
    // connection. Never attempt to clean up that foreign generation.
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON;
        PRAGMA fullfsync=ON; PRAGMA synchronous=EXTRA;",
    )?;
    if reader {
        db.execute_batch("PRAGMA query_only=ON")?;
    }
    let mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    require(mode == "delete")?;
    for (pragma, expected) in [
        ("PRAGMA trusted_schema", 0),
        ("PRAGMA foreign_keys", 1),
        ("PRAGMA fullfsync", 1),
        ("PRAGMA synchronous", 3),
        ("PRAGMA query_only", i64::from(reader)),
    ] {
        require(db.query_row(pragma, [], |r| r.get::<_, i64>(0))? == expected)?;
    }
    // SQLite handles sealed (hot) journals on the first read. Only an
    // owned writer can reconcile a surviving unsealed journal.
    let hot = matches!(recovery, Some(super::rollback::Journal::Hot));
    match (access, recovery) {
        (Access::Writer(id), Some(super::rollback::Journal::Unsealed(orphan))) => {
            orphan.retire(&db, path, id, before)?;
        }
        (Access::Writer(_), Some(super::rollback::Journal::Hot)) => {
            // Recovery may have run while synchronous=EXTRA was being set.
            files::sync_and_close(File::open(dir)?)?;
        }
        (_, None) => {}
        _ => return Err(changed()),
    }
    let after = stamp(path, false)?;
    same_file(before, after)?;
    stable(hot || after == before)?;
    Ok((db, after))
}

pub(super) fn data_version(db: &Connection) -> Result<i64> {
    Ok(db
        .prepare_cached("PRAGMA data_version")?
        .query_row([], |r| r.get(0))?)
}

pub(super) fn exact_size(db: &Connection, stamp: Version) -> Result<()> {
    let page_count: u64 = db.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let page_size: u64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    require(page_count != 0 && page_count.checked_mul(page_size) == Some(stamp.size))
}
