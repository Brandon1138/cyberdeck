use super::{Result, StoreError, check};
use crate::store::lines::Version;
use nix::{
    fcntl::{OFlag, openat},
    sys::stat::Mode,
};
use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::{Component, Path},
};

pub(super) const FRAME: usize = 1024 * 1024;
pub(super) const CHUNK: usize = 64 * 1024;

pub fn open_contained_source(root: &Path, path: &Path) -> Result<File> {
    open_beneath(root, path, false)
}

// Pin every ancestor with an owned FD, including during discovery. Never
// canonicalize a worker-controlled suffix and then reopen it by path.
pub(super) fn open_beneath(root: &Path, path: &Path, directory: bool) -> Result<File> {
    let suffix = path
        .strip_prefix(root)
        .map_err(|_| StoreError::Invalid("ACTIVITY_SOURCE_ESCAPE"))?;
    check(
        !suffix.as_os_str().is_empty()
            && suffix
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
        "ACTIVITY_SOURCE_ESCAPE",
    )?;
    let mut current = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    let mut parts = suffix.components().peekable();
    while let Some(part) = parts.next() {
        let mut flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        if directory || parts.peek().is_some() {
            flags |= OFlag::O_DIRECTORY;
        }
        current = openat(&current, Path::new(part.as_os_str()), flags, Mode::empty())
            .map_err(io::Error::from)?
            .into();
    }
    Ok(current)
}

pub(super) fn stamp(file: &File) -> Result<Version> {
    let meta = file.metadata()?;
    check(
        meta.is_file() && meta.len() <= 512 * 1024 * 1024,
        "ACTIVITY_SOURCE_LIMIT",
    )?;
    Ok(meta.into())
}

pub fn native_source_lines(
    root: &Path,
    path: &Path,
    offset: u64,
    mut visit: impl FnMut(u64, u64, &str) -> Result<bool>,
) -> Result<u64> {
    let file = open_contained_source(root, path)?;
    let size = stamp(&file)?.size;
    scan(&file, offset, size, |offset, raw| {
        visit(
            offset,
            offset + raw.len() as u64,
            &String::from_utf8_lossy(&raw[..raw.len() - 1]),
        )
    })
}

// store::lines::committed_file_lines doesn't bound a torn line or expose
// raw bytes for the cursor hash. This visitor includes the terminating LF.
pub(super) fn scan(
    file: &File,
    mut offset: u64,
    end: u64,
    mut visit: impl FnMut(u64, &[u8]) -> Result<bool>,
) -> Result<u64> {
    check(offset <= end, "ACTIVITY_SOURCE_TRUNCATED")?;
    if offset == end {
        return Ok(offset);
    }
    let mut buf = vec![0; CHUNK];
    let mut pending = Vec::new();
    let mut position = offset;
    while position < end {
        let len = (end - position).min(CHUNK as u64) as usize;
        let n = file.read_at(&mut buf[..len], position)?;
        check(n > 0, "ACTIVITY_SOURCE_TRUNCATED")?;
        position += n as u64;
        for part in buf[..n].split_inclusive(|b| *b == b'\n') {
            let complete = part.last() == Some(&b'\n');
            check(
                pending.len() + part.len() <= FRAME + usize::from(complete),
                "ACTIVITY_SOURCE_FRAME_LIMIT",
            )?;
            if !complete {
                pending.extend_from_slice(part);
                continue;
            }
            let raw = if pending.is_empty() {
                part
            } else {
                pending.extend_from_slice(part);
                &pending
            };
            let more = visit(offset, raw)?;
            offset += raw.len() as u64;
            if !more {
                return Ok(offset);
            }
            pending.clear();
        }
    }
    Ok(offset)
}
