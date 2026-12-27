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

pub(super) fn matches(file: &File, size: u64, expected: &Sha256) -> Result<bool> {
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

fn grew(a: Version, b: Version) -> bool {
    a.dev == b.dev && a.ino == b.ino && a.size < b.size
}

/// A read-only consumer can use the byte cut it started with, even if a
/// writer appended during expensive decoding. Authenticate every byte again
/// inside a stable descriptor/path interval. Growth alone proves nothing.
fn validate_cut(path: &Path, file: &File, cut: Version, hash: &Sha256) -> Result<()> {
    // Hashing can itself outlast the interval between appends. For bounded
    // cuts pin a private byte copy inside the stable interval, then hash the
    // copy outside it. Larger journals keep the streaming memory bound.
    let mut copy = Vec::new();
    let mut previous = cut;
    for _ in 0..3 {
        let current = Version::from(file.metadata()?);
        if current == cut {
            if version(path)? == Some(cut) {
                return Ok(());
            }
            continue;
        }
        if !grew(previous, current) {
            break;
        }
        let buffered = cut.size <= 8 * 1024 * 1024;
        if buffered {
            copy.resize(cut.size as usize, 0);
            file.read_exact_at(&mut copy, 0)?;
        } else if !matches(file, cut.size, hash)? {
            break;
        }
        if current == Version::from(file.metadata()?) && version(path)? == Some(current) {
            if !buffered || Sha256::digest(&copy) == hash.clone().finalize() {
                return Ok(());
            }
            break;
        }
        previous = current;
    }
    Err(StoreError::Changed("Journal changed during validation"))
}

#[derive(Clone, Copy, PartialEq)]
enum Selection {
    Exact,
    Reconcile,
    Evidence,
}

/// Exclusive mutable access is the queue. A dropped or failed projection is
/// never published. Selectors can only return owned results.
pub struct ValidatedJournal<F: JournalFold> {
    path: PathBuf,
    projector: F,
    cached: Option<Projection<F::State>>,
}
impl<F: JournalFold> ValidatedJournal<F> {
    /// A derived index can outlive the decoded projection.
    pub(super) fn release_projection(&mut self) {
        self.cached = None;
    }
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
        let mut resume = None;
        if let Some(mut p) = prior {
            if p.version == before && (p.repair.is_some() || p.projected == before.size) {
                return Ok(p);
            }
            if p.version == before
                && let Some(expected) = &p.expected
                && matches(file, before.size, expected)?
            {
                committed_file_lines(
                    file,
                    p.projected,
                    Some(before.size),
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
            // Only reuse a fully folded, newline-committed prefix. Never
            // resume across a pending own write or a previously seen tail.
            if grew(p.version, before)
                && p.projected == p.version.size
                && p.repair.is_none()
                && let Some(expected) = p.expected
                && matches(file, p.version.size, &expected)?
            {
                resume = Some((p.state, expected, p.projected, p.lines));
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
        let (mut state, mut expected, offset, mut lines) = resume.unwrap_or_default();
        // Both callbacks are invoked synchronously, never nested.
        let cell = std::cell::RefCell::new(&mut state);
        let boundary = committed_file_lines(
            file,
            offset,
            Some(before.size),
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
        self.read_inner(Selection::Exact, select)
    }

    /// Strict snapshot with incremental validation for other writers' appends.
    /// Only for folds that keep their entire private state between lines.
    pub(super) fn read_reconciled<T>(
        &mut self,
        select: impl FnOnce(&F::State) -> T,
    ) -> Result<(T, JournalSnapshot)> {
        self.read_inner(Selection::Reconcile, select)
    }

    /// Only for evidence. A selected prefix must never authorize CAS, repair,
    /// a deletion or a lease decision. Deliberately return no version token.
    pub(super) fn read_cut<T>(&mut self, select: impl FnOnce(&F::State) -> T) -> Result<T> {
        self.read_inner(Selection::Evidence, select)
            .map(|pair| pair.0)
    }

    /// Recheck a read-only prefix across selection of a dependent journal.
    /// The caller keeps exclusive access from read_cut through this call.
    pub(super) fn recheck_cut(&self) -> Result<()> {
        let changed = StoreError::Changed("Journal changed during validation");
        match (&self.cached, optional(File::open(&self.path))?) {
            (None, None) => Ok(()),
            (Some(p), Some(file)) => validate_cut(
                &self.path,
                &file,
                p.version,
                p.expected.as_ref().ok_or(changed)?,
            ),
            _ => Err(changed),
        }
    }

    fn read_inner<T>(
        &mut self,
        mode: Selection,
        select: impl FnOnce(&F::State) -> T,
    ) -> Result<(T, JournalSnapshot)> {
        let mut candidate = self.cached.take();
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
            let prior = candidate.take().filter(|p| {
                p.version == before || (mode != Selection::Exact && grew(p.version, before))
            });
            let p = self.project(&file, before, prior)?;
            if mode == Selection::Evidence
                && let Some(hash) = &p.expected
            {
                validate_cut(&self.path, &file, before, hash)?;
            } else {
                let after = Version::from(file.metadata()?);
                if before != after || Some(before) != version(&self.path)? {
                    if mode == Selection::Reconcile && grew(before, after) {
                        candidate = Some(p);
                    }
                    continue;
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, fs};

    struct Numbers<'a>(&'a dyn Fn(usize) -> Result<()>);
    impl JournalFold for Numbers<'_> {
        type State = Vec<u64>;
        fn fold(&self, out: &mut Vec<u64>, line: &str, n: usize) -> Result<()> {
            assert_eq!(n, out.len() + 1);
            out.push(serde_json::from_str(line)?);
            (self.0)(n)
        }
    }

    #[test]
    fn evidence_cut_is_finite_and_validates_every_byte_before_suffix_reuse() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("evidence");
        fs::write(&path, "1\n")?;
        let calls = Cell::new(0);
        let append = |n| {
            calls.set(calls.get() + 1);
            // Each attempt at a complete replay would cause another append.
            if n == 1 {
                open_private_append_file(&path)?.write_all(b"2\n")?;
            }
            Ok(())
        };
        let mut reader = ValidatedJournal::new(&path, Numbers(&append));
        assert_eq!(reader.read_cut(Clone::clone)?, [1]);
        assert_eq!(reader.read_cut(Clone::clone)?, [1, 2]);
        assert_eq!(calls.get(), 2);
        // Same inode, same endpoints and growth, but a corrupted middle.
        fs::write(&path, "1\nx\n3\n")?;
        assert!(reader.read_cut(Clone::clone).is_err());
        assert!(reader.read_cut(Clone::clone).is_err());
        Ok(())
    }

    #[test]
    fn strict_reconciliation_advances_the_suffix_and_never_issues_a_stale_token() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("log");
        fs::write(&path, "1\n")?;
        let calls = Cell::new(0);
        let grow = |n| {
            calls.set(calls.get() + 1);
            if n < 3 && calls.get() <= 2 {
                writeln!(open_private_append_file(&path)?, "{}", n + 1)?;
            }
            Ok(())
        };
        let mut reader = ValidatedJournal::new(&path, Numbers(&grow));
        let (values, token) = reader.read_reconciled(Clone::clone)?;
        assert_eq!(values, [1, 2, 3]);
        assert_eq!(calls.get(), 3);
        assert_eq!(token.committed_bytes(), 6);
        reader.assert_current(&token)?;
        open_private_append_file(&path)?.write_all(b"4")?;
        assert_eq!(reader.read_cut(Clone::clone)?, [1, 2, 3]);
        assert!(reader.assert_current(&token).is_err());
        open_private_append_file(&path)?.write_all(b"0\n")?;
        assert_eq!(reader.read_cut(Clone::clone)?, [1, 2, 3, 40]);
        Ok(())
    }

    #[test]
    fn raced_prefix_edits_rotation_and_truncation_cannot_publish_a_cut() -> Result<()> {
        for mode in ["overwrite-and-grow", "replace", "truncate", "same-size"] {
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("log");
            fs::write(&path, "1\n2\n3\n")?;
            let race = |n| {
                if n == 3 {
                    match mode {
                        "overwrite-and-grow" => fs::write(&path, "1\nx\n3\n4\n")?,
                        "replace" => {
                            super::super::files::write_atomic_private_file(&path, "1\n2\n3\n4\n")?
                        }
                        "truncate" => fs::write(&path, "1\n")?,
                        _ => fs::write(&path, "1\nx\n3\n")?,
                    }
                }
                Ok(())
            };
            let mut reader = ValidatedJournal::new(&path, Numbers(&race));
            assert!(matches!(
                reader.read_cut(|_| panic!("published {mode}")),
                Err(StoreError::Changed(_))
            ));
            assert!(reader.cached.is_none());
        }
        Ok(())
    }
}
