use super::files::optional;
use super::{Result, StoreError};
use std::fs::{File, Metadata};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
}
impl From<Metadata> for Version {
    fn from(m: Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
            ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
        }
    }
}
pub(crate) fn version(path: &Path) -> Result<Option<Version>> {
    Ok(optional(path.metadata())?.map(Version::from))
}

/// Cheap cache generation for a broker-written journal: any append, replace or
/// chmod changes it. `None` (uncacheable) when the path cannot be stat'ed for
/// any reason other than absence.
pub(crate) fn stamp(path: &Path) -> Option<[u64; 2]> {
    use std::hash::{Hash, Hasher};
    match path.metadata() {
        Ok(m) => {
            let v = Version::from(m);
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (v.dev, v.ino, v.mtime_ns, v.ctime_ns).hash(&mut h);
            Some([v.size, h.finish()])
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some([u64::MAX, 0]),
        Err(_) => None,
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Boundary {
    /// Original byte position immediately after the final LF. Repair only here.
    pub committed_bytes: u64,
    /// TS notification log completeBytes, after lossy UTF-8 decode and
    /// re-encode. For a positioned read this counts the scanned suffix only.
    pub complete_bytes: u64,
    pub tail_bytes: u64,
    pub lines: usize,
}

/// Like committedFileLines, preserve CR and the caller's descriptor position.
/// Only one partial record and a 64 KiB chunk are buffered. Offsets count
/// original bytes even for malformed UTF-8.
pub fn committed_file_lines(
    file: &File,
    offset: u64,
    limit: Option<u64>,
    mut chunk: impl FnMut(&[u8]),
    mut visit: impl FnMut(&str, u64, usize) -> Result<()>,
    mut tail: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Boundary> {
    let mut pos = offset;
    let mut result = Boundary {
        committed_bytes: offset,
        ..Default::default()
    };
    let mut buf = vec![0; 64 * 1024];
    let mut fragments = Vec::new();
    loop {
        let n = limit.map_or(buf.len(), |end| {
            end.saturating_sub(pos).min(buf.len() as u64) as usize
        });
        if n == 0 {
            break;
        }
        let count = file.read_at(&mut buf[..n], pos)?;
        if count == 0 {
            if limit.is_some() {
                return Err(StoreError::Changed("Transcript changed during read"));
            }
            break;
        }
        let bytes = &buf[..count];
        chunk(bytes);
        let mut start = 0;
        for newline in memchr::memchr_iter(b'\n', bytes) {
            let mut line = &bytes[start..newline];
            if !fragments.is_empty() {
                fragments.extend_from_slice(line);
                line = &fragments;
            }
            let decoded = String::from_utf8_lossy(line);
            result.complete_bytes += decoded.len() as u64 + 1;
            visit(&decoded, result.committed_bytes, line.len() + 1)?;
            result.lines += 1;
            start = newline + 1;
            result.committed_bytes = pos + start as u64;
            fragments.clear();
        }
        fragments.extend_from_slice(&bytes[start..]);
        pos += count as u64;
    }
    if !fragments.is_empty() {
        tail(&fragments)?;
    }
    result.tail_bytes = fragments.len() as u64;
    Ok(result)
}
pub fn complete_jsonl_lines(
    path: &Path,
    visit: impl FnMut(&str, usize) -> Result<()>,
) -> Result<Boundary> {
    visit_committed(optional(File::open(path))?.as_ref(), visit)
}

pub fn visit_committed(
    file: Option<&File>,
    mut visit: impl FnMut(&str, usize) -> Result<()>,
) -> Result<Boundary> {
    let Some(file) = file else {
        return Ok(Boundary::default());
    };
    let mut number = 0;
    committed_file_lines(
        file,
        0,
        None,
        |_| {},
        |line, _, _| {
            number += 1;
            visit(line, number)
        },
        |_| Ok(()),
    )
}

/// A non-authority cursor. The caller supplies reset and visit callbacks
/// operating on one projection. Never consume a partial record.
#[derive(Default)]
pub struct JsonlOffsetReader {
    offset: u64,
    path: PathBuf,
    prior: Option<Version>,
    prefix: Vec<u8>,
    boundary: Vec<u8>,
}
impl JsonlOffsetReader {
    pub fn offset(&self) -> u64 {
        self.offset
    }
    pub fn scan<S>(
        &mut self,
        path: &Path,
        state: &mut S,
        mut reset: impl FnMut(&mut S),
        mut visit: impl FnMut(&mut S, &str, u64, usize) -> Result<()>,
    ) -> Result<()> {
        let Some(file) = optional(File::open(path))? else {
            *self = Self::default();
            reset(state);
            return Ok(());
        };
        let stamp = Version::from(file.metadata()?);
        if self.path == path && self.prior == Some(stamp) {
            return Ok(());
        }
        let sample = |pos, len| -> Result<Vec<u8>> {
            let mut data = vec![0; len];
            let n = file.read_at(&mut data, pos)?;
            data.truncate(n);
            Ok(data)
        };
        if self.path != path
            || self
                .prior
                .is_none_or(|v| v.dev != stamp.dev || v.ino != stamp.ino || stamp.size <= v.size)
            || sample(0, self.prefix.len())? != self.prefix
            || sample(
                self.offset.saturating_sub(self.boundary.len() as u64),
                self.boundary.len(),
            )? != self.boundary
        {
            *self = Self::default();
            reset(state);
        }
        let scan = committed_file_lines(
            &file,
            self.offset,
            Some(stamp.size),
            |_| {},
            |line, start, len| {
                visit(state, line.strip_suffix('\r').unwrap_or(line), start, len)?;
                self.offset = start + len as u64;
                Ok(())
            },
            |_| Ok(()),
        );
        if matches!(
            scan,
            Err(StoreError::Changed("Transcript changed during read"))
        ) {
            *self = Self::default();
            reset(state);
        }
        scan?;
        self.path = path.into();
        self.prior = Some(stamp);
        let len = self.offset.min(256) as usize;
        self.prefix = sample(0, len)?;
        self.boundary = sample(self.offset.saturating_sub(256), len)?;
        Ok(())
    }
}
