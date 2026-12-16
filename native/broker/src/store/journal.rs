use super::files::{open_private_append_file, optional, write_atomic_private_body};
use super::lines::{Version, committed_file_lines, version};
use super::{Result, StoreError, wire};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct Journal {
    pub path: PathBuf,
}
impl Journal {
    pub fn new(state: &Path) -> Self {
        Self {
            path: state.join("events.jsonl"),
        }
    }
    /// The broker event journal is deliberately *not* fsynced.
    pub fn append(&self, event: &Value) -> Result<()> {
        let validated = crate::jsjson::Document(wire::parse("broker", event)?);
        let mut file = open_private_append_file(&self.path)?;
        file.write_all(&wire::line(&validated)?)?;
        super::files::close(file)
    }
}

pub trait JournalFold {
    type State: Default;
    /// Full text/bytes/lines projectors consume a descriptor instead of
    /// copying an entire journal into a string. They never inherit progress
    /// or carry a repair token. None denotes a missing file.
    fn project_file(&self, _file: Option<&File>) -> Option<Result<Self::State>> {
        None
    }
    fn fold(&self, state: &mut Self::State, line: &str, number: usize) -> Result<()>;
    fn tail(&self, _state: &mut Self::State, _bytes: &[u8]) -> Result<()> {
        Ok(())
    }
}

pub struct FullReplay<T>(pub fn(Option<&File>) -> Result<T>);
impl<T: Default> JournalFold for FullReplay<T> {
    type State = T;
    fn project_file(&self, file: Option<&File>) -> Option<Result<T>> {
        Some((self.0)(file))
    }
    fn fold(&self, _: &mut T, _: &str, _: usize) -> Result<()> {
        Err(StoreError::Invalid(
            "Incremental fold requested for full replay",
        ))
    }
}

#[derive(Clone, Debug)]
pub struct JournalSnapshot {
    version: Option<Version>,
    committed_bytes: u64,
    // Identity, not equality of metadata, authorizes a repair.
    repair: Option<Arc<()>>,
}
impl JournalSnapshot {
    pub fn version(&self) -> Option<Version> {
        self.version
    }
    pub fn committed_bytes(&self) -> u64 {
        self.committed_bytes
    }
    pub fn has_tail(&self) -> bool {
        self.repair.is_some()
    }
}

struct Projection<T> {
    state: T,
    version: Version,
    expected: Option<Sha256>,
    projected: u64,
    lines: usize,
    repair: Option<Arc<()>>,
}

fn matches(file: &File, size: u64, expected: &Sha256) -> Result<bool> {
    let mut buffer = vec![0; size.min(1024 * 1024) as usize];
    let mut hash = Sha256::new();
    let mut position = 0;
    while position < size {
        let len = (size - position).min(buffer.len() as u64) as usize;
        let n = file.read_at(&mut buffer[..len], position)?;
        if n == 0 {
            return Ok(false);
        }
        hash.update(&buffer[..n]);
        position += n as u64;
    }
    Ok(hash.finalize() == expected.clone().finalize())
}

/// Exclusive mutable access is the queue. A dropped or failed projection is
/// never published. Selectors can only return owned results.
pub struct ValidatedJournal<F: JournalFold> {
    path: PathBuf,
    projector: F,
    cached: Option<Projection<F::State>>,
}
impl<T: Default> ValidatedJournal<FullReplay<T>> {
    /// A full-file reader has neither incremental progress nor a repair
    /// token. Its derived index can outlive the decoded projection.
    pub(super) fn release_projection(&mut self) {
        self.cached = None;
    }
}

impl<F: JournalFold> ValidatedJournal<F> {
    pub fn new(path: impl Into<PathBuf>, projector: F) -> Self {
        Self {
            path: path.into(),
            projector,
            cached: None,
        }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn project(
        &self,
        file: &File,
        before: Version,
        prior: Option<Projection<F::State>>,
    ) -> Result<Projection<F::State>> {
        if let Some(mut p) = prior {
            if p.repair.is_some() || p.projected == before.size {
                return Ok(p);
            }
            if let Some(expected) = &p.expected
                && matches(file, before.size, expected)?
            {
                committed_file_lines(
                    file,
                    p.projected,
                    None,
                    |_| {},
                    |line, _, _| {
                        p.lines += 1;
                        self.projector.fold(&mut p.state, line, p.lines)
                    },
                    |_| Ok(()),
                )?;
                p.projected = before.size;
                return Ok(p);
            }
        }
        if let Some(projected) = self.projector.project_file(Some(file)) {
            return Ok(Projection {
                state: projected?,
                version: before,
                expected: None,
                projected: before.size,
                lines: 0,
                repair: None,
            });
        }
        let mut state = F::State::default();
        let mut expected = Sha256::new();
        let mut lines = 0;
        // Both callbacks are invoked synchronously, never nested.
        let cell = std::cell::RefCell::new(&mut state);
        let boundary = committed_file_lines(
            file,
            0,
            None,
            |bytes| expected.update(bytes),
            |line, _, _| {
                lines += 1;
                self.projector.fold(*cell.borrow_mut(), line, lines)
            },
            |tail| self.projector.tail(*cell.borrow_mut(), tail),
        )?;
        Ok(Projection {
            state,
            version: before,
            expected: Some(expected),
            projected: boundary.committed_bytes,
            lines,
            repair: (boundary.tail_bytes != 0).then(|| Arc::new(())),
        })
    }

    pub fn read_snapshot<T>(
        &mut self,
        select: impl FnOnce(&F::State) -> T,
    ) -> Result<(T, JournalSnapshot)> {
        for _ in 0..3 {
            let Some(file) = optional(File::open(&self.path))? else {
                self.cached = None;
                return Ok((
                    select(
                        &self
                            .projector
                            .project_file(None)
                            .transpose()?
                            .unwrap_or_default(),
                    ),
                    JournalSnapshot {
                        version: None,
                        committed_bytes: 0,
                        repair: None,
                    },
                ));
            };
            let before = Version::from(file.metadata()?);
            let prior = self.cached.take().filter(|p| p.version == before);
            let p = self.project(&file, before, prior)?;
            if before != Version::from(file.metadata()?) || Some(before) != version(&self.path)? {
                continue;
            }
            let snapshot = JournalSnapshot {
                version: Some(before),
                committed_bytes: p.projected,
                repair: p.repair.clone(),
            };
            let result = select(&p.state);
            self.cached = Some(p);
            return Ok((result, snapshot));
        }
        Err(StoreError::Changed("Journal changed during validation"))
    }
    /// Hand off the digest of the bytes actually scanned by a streaming
    /// fold. Never reconstruct it from normalized rows or a second descriptor.
    pub(super) fn validated_digest(&self) -> Option<Sha256> {
        self.cached.as_ref()?.expected.clone()
    }

    pub fn read_selected<T>(&mut self, select: impl FnOnce(&F::State) -> T) -> Result<T> {
        self.read_snapshot(select).map(|p| p.0)
    }
    pub fn read(&mut self) -> Result<F::State>
    where
        F::State: Clone,
    {
        self.read_selected(Clone::clone)
    }
    pub fn assert_current(&self, snapshot: &JournalSnapshot) -> Result<()> {
        if version(&self.path)? != snapshot.version {
            return Err(StoreError::Changed("Journal changed before publication"));
        }
        Ok(())
    }

    // Coordination verifies the descriptor again at append. If an upgrade
    // needs chmod, do it only for an admitted append and authenticate all
    // selected bytes before adopting the new ctime.
    pub(super) fn private_append_version(
        &self,
        snapshot: &JournalSnapshot,
    ) -> Result<Option<Version>> {
        let changed = || StoreError::Changed("Journal changed before publication");
        let info = optional(self.path.metadata())?;
        let private = info
            .as_ref()
            .is_none_or(|m| m.permissions().mode() & 0o7777 == 0o600);
        if info.map(Version::from) != snapshot.version {
            return Err(changed());
        }
        if private {
            return Ok(snapshot.version);
        }
        let before = snapshot.version.ok_or_else(changed)?;
        let hash = self
            .cached
            .as_ref()
            .and_then(|p| p.expected.as_ref())
            .ok_or_else(changed)?;
        super::files::close(open_private_append_file(&self.path)?)?;
        let file = File::open(&self.path)?;
        let after = Version::from(file.metadata()?);
        if (after.dev, after.ino, after.size) != (before.dev, before.ino, before.size)
            || !matches(&file, after.size, hash)?
            || version(&self.path)? != Some(after)
        {
            return Err(changed());
        }
        Ok(Some(after))
    }

    pub fn repair_tail(&mut self, snapshot: &JournalSnapshot) -> Result<()> {
        self.repair_tail_with_hook(snapshot, || Ok(()))
    }

    /// Deterministic fault injection after temporary sync and close. The real
    /// version guard always runs after the hook and cannot be replaced by it.
    #[doc(hidden)]
    pub fn repair_tail_with_hook(
        &mut self,
        snapshot: &JournalSnapshot,
        after_close: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let repair = self.cached.as_ref().and_then(|p| p.repair.as_ref());
        if !repair
            .zip(snapshot.repair.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
        {
            return Err(StoreError::Changed("Journal changed since tail selection"));
        }
        self.cached = None;
        write_atomic_private_body(
            &self.path,
            |out| {
                let file = optional(File::open(&self.path))?.ok_or(StoreError::Changed(
                    "Journal disappeared before tail repair",
                ))?;
                let check = || -> Result<()> {
                    if Some(file.metadata()?.into()) != snapshot.version {
                        return Err(StoreError::Changed("Journal changed during tail repair"));
                    }
                    Ok(())
                };
                check()?;
                if io::copy(&mut (&file).take(snapshot.committed_bytes), out)?
                    != snapshot.committed_bytes
                {
                    return Err(StoreError::Changed("Journal truncated during tail repair"));
                }
                check()?;
                self.assert_current(snapshot)
            },
            || {
                after_close()?;
                self.assert_current(snapshot)
            },
        )
    }

    pub fn append(&mut self, record: &Value, snapshot: Option<&JournalSnapshot>) -> Result<()> {
        self.append_with(record, snapshot, |mut file, body| {
            file.write_all(&body)?;
            let version = file.metadata().ok().map(Version::from);
            super::files::sync_and_close(file)?;
            Ok(version)
        })
    }

    // Coordination keeps proof of an uncertain write across failed folds.
    // Its barrier needs the actual descriptor and the exact serialized line.
    pub(super) fn append_with(
        &mut self,
        record: &Value,
        snapshot: Option<&JournalSnapshot>,
        write: impl FnOnce(File, Vec<u8>) -> Result<Option<Version>>,
    ) -> Result<()> {
        let body = wire::line(record)?;
        let cached = self
            .cached
            .take()
            .filter(|p| p.repair.is_none() && p.expected.is_some());
        let file = open_private_append_file(&self.path)?;
        let before = if let Some(token) = snapshot {
            let v = Version::from(file.metadata()?);
            if v.size != token.committed_bytes
                || token.version.is_some_and(|prior| prior != v)
                || Some(v) != version(&self.path)?
            {
                return Err(StoreError::Changed("Journal changed before append"));
            }
            Some(v)
        } else if cached.is_some() {
            file.metadata().ok().map(Version::from)
        } else {
            None
        };
        let mut cached = cached.filter(|p| Some(p.version) == before);
        if let Some(hash) = cached.as_mut().and_then(|p| p.expected.as_mut()) {
            hash.update(&body);
        }
        let len = body.len() as u64;
        let after = write(file, body)?;
        let candidate = cached.and_then(|mut p| {
            let v = after?;
            if v.dev != p.version.dev || v.ino != p.version.ino || v.size != p.version.size + len {
                return None;
            }
            p.version = v;
            Some(p)
        });
        self.cached = candidate;
        Ok(())
    }
}
