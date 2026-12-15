//! The registry owns this fence across writer sessions. Acquire it before
//! the replay cache and SQLite. A shadow projection has no fence.
use crate::{
    projection::shared::{Cache, Shared},
    store::{
        Result, StoreError, files,
        lines::{Version, version},
    },
};
use parking_lot::Mutex;
use std::{fs::File, io::Write, os::unix::fs::FileExt, path::Path};

#[cfg(test)]
type SyncHook = Box<dyn Fn() -> Result<()> + Send>;

#[derive(Default)]
pub(crate) struct Publication {
    pub(super) pending: Mutex<Option<Uncertain>>,
    #[cfg(test)]
    pub(crate) selections: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) before_sync: Mutex<Option<SyncHook>>,
}

pub(super) struct Uncertain {
    before: Version,
    written: Option<Version>,
    body: Vec<u8>,
}

fn changed() -> StoreError {
    StoreError::Changed("Worker coordination journal changed during publication")
}

pub(super) fn path(shared: &Shared) -> std::path::PathBuf {
    shared
        .ctx
        .state_dir
        .join("orchestration/worker-coordination-v1.jsonl")
}

impl Publication {
    pub(crate) fn refresh<T>(shared: &Shared, load: impl FnOnce() -> Result<T>) -> Result<T> {
        if shared.publication.get().is_some() {
            files::with_journal_exclusivity(&path(shared), load)
        } else {
            load()
        }
    }

    fn sync(&self, file: File) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = &*self.before_sync.lock() {
            hook()?;
        }
        files::sync_and_close(file)
    }

    pub(super) fn write(
        &self,
        pending: &mut Option<Uncertain>,
        path: &Path,
        expected: Option<Version>,
        mut file: File,
        body: Vec<u8>,
    ) -> Result<Version> {
        let before = Version::from(file.metadata()?);
        if expected.map_or(before.size != 0, |v| v != before) || version(path)? != Some(before) {
            return Err(changed());
        }
        // Arm before the first byte. Even an ambiguous write_all / close
        // error must not allow the next selector to trust an LF by itself.
        let proof = pending.insert(Uncertain {
            before,
            written: None,
            body,
        });
        file.write_all(&proof.body)?;
        let after = Version::from(file.metadata()?);
        proof.written = Some(after);
        if after.size != before.size + proof.body.len() as u64 {
            return Err(changed());
        }
        self.sync(file)?;
        if version(path)? != Some(after) {
            return Err(changed());
        }
        *pending = None;
        Ok(after)
    }

    // Only under BEGIN IMMEDIATE. Never truncate or adopt a replacement, a
    // different line, or unrelated growth. Short own writes cannot contain LF
    // and are handled by ordinary torn-tail repair on the next valid append.
    pub(super) fn recover(
        &self,
        shared: &Shared,
        path: &Path,
        pending: &mut Option<Uncertain>,
    ) -> Result<()> {
        let Some(proof) = pending else { return Ok(()) };
        let file = File::options().read(true).write(true).open(path)?;
        let current = Version::from(file.metadata()?);
        let before = proof.before;
        let len = current.size.checked_sub(before.size).ok_or_else(changed)?;
        if (current.dev, current.ino) != (before.dev, before.ino)
            || proof.written.is_some_and(|v| v != current)
            || len > proof.body.len() as u64
            || version(path)? != Some(current)
        {
            return Err(changed());
        }
        let mut bytes = vec![0; len as usize];
        file.read_exact_at(&mut bytes, before.size)?;
        if !proof.body.starts_with(&bytes) || Version::from(file.metadata()?) != current {
            return Err(changed());
        }
        let complete = len == proof.body.len() as u64;
        if complete {
            self.sync(file)?;
        } else {
            files::close(file)?;
        }
        if version(path)? != Some(current) {
            return Err(changed());
        }
        if complete {
            shared.invalidate(Cache::Replay);
        }
        *pending = None;
        Ok(())
    }

    pub(crate) fn reader<'a>(&'a self, shared: &Shared) -> Result<impl Drop + use<'a>> {
        let mut pending = self.pending.lock();
        if pending.is_some() {
            let path = path(shared);
            files::with_journal_exclusivity(&path, || self.recover(shared, &path, &mut pending))?;
        }
        Ok(pending)
    }
}
