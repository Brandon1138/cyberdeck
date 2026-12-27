//! The registry owns this fence across writer sessions. Acquire it before
//! the replay cache and SQLite. A shadow projection has no fence.
use super::sqlite;
use crate::{
    projection::shared::{Cache, Shared},
    store::{
        Result, StoreError, files,
        lines::{Version, version},
    },
};
use parking_lot::{Mutex, MutexGuard};
use sha2::Sha256;
use std::{
    fs::{File, Metadata},
    io::Write,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::Path,
};

#[cfg(test)]
type SyncHook = Box<dyn Fn() -> Result<()> + Send>;

#[derive(Default)]
pub(crate) struct Publication {
    binding: std::sync::OnceLock<Option<sqlite::Selection>>,
    sql: Mutex<SqlPublication>,
    ownership: Mutex<Option<Ownership>>,
    pub(super) pending: Mutex<Option<Uncertain>>,
    #[cfg(test)]
    pub(crate) selections: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) blocked_sql_readers: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) before_sync: Mutex<Option<SyncHook>>,
    #[cfg(test)]
    pub(crate) after_sql_commit: Mutex<Option<SyncHook>>,
}

// Cache readers may already hold replay. They must not take pending, since
// another reader can hold pending while waiting for replay. The SQLite
// writer instead holds this smaller lock from arming through publication.
// Its only access to the replay slot during this interval is try_lock.
#[derive(Default)]
pub(super) enum SqlPublication {
    #[default]
    Empty,
    Committed(Version),
    Uncertain,
}

pub(super) struct Uncertain {
    before: Version,
    written: Option<Version>,
    body: Vec<u8>,
}

// Retain the public error code and message prefix. A shared broker log
// should distinguish the guard that failed without exposing any record.
macro_rules! changed {
    ($stage:literal) => {
        StoreError::Changed(concat!(
            "Worker coordination journal changed during publication (",
            $stage,
            ")"
        ))
    };
}

pub(super) fn path(shared: &Shared) -> std::path::PathBuf {
    shared
        .ctx
        .state_dir
        .join("orchestration/worker-coordination-v1.jsonl")
}

impl Publication {
    // The first writer selection pins the authority until process exit.
    // No apparent change of mode, external edit or ambiguous commit may
    // be silently adopted from an old projection by another request.
    pub(super) fn bind(&self, path: &Path) -> Result<Option<sqlite::Selection>> {
        if let Some(Some(bound)) = self.binding.get() {
            // checked_sql resolves the current selector under the commit
            // mutex and compares it with this immutable binding.
            drop(self.checked_sql(path)?);
            return Ok(Some(bound.clone()));
        }
        let selection = sqlite::selected(path)?;
        if self.binding.get_or_init(|| selection.clone()) != &selection {
            return Err(changed!("authority changed"));
        }
        self.check_sql(path)?;
        Ok(selection)
    }

    // A page can already hold the replay mutex. Cache hits must never
    // acquire pending recursively, or return a pre-commit view while held.
    pub(crate) fn check_cache(&self, shared: &Shared) -> Result<()> {
        if matches!(self.binding.get(), Some(Some(_))) {
            self.check_sql(&path(shared))?;
        }
        Ok(())
    }

    fn checked_sql(&self, path: &Path) -> Result<MutexGuard<'_, SqlPublication>> {
        #[cfg(test)]
        let state = self.sql.try_lock().unwrap_or_else(|| {
            self.blocked_sql_readers
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            self.sql.lock()
        });
        #[cfg(not(test))]
        let state = self.sql.lock();
        if matches!(*state, SqlPublication::Uncertain) {
            return Err(changed!("uncertain SQLite commit requires restart"));
        }
        let Some(Some(bound)) = self.binding.get() else {
            return Err(changed!("authority changed"));
        };
        // Recheck the exact version on the generation just selected. A
        // second independent selector resolution could name another store.
        if sqlite::selected(path)?.as_ref() != Some(bound)
            || matches!(*state, SqlPublication::Committed(version)
                if bound.committed_stamp(path)? != version)
        {
            return Err(changed!("SQLite selection changed"));
        }
        Ok(state)
    }

    pub(super) fn sql_version(&self, path: &Path) -> Result<Version> {
        match *self.checked_sql(path)? {
            SqlPublication::Committed(version) => Ok(version),
            _ => Err(changed!("missing SQLite publication")),
        }
    }

    pub(super) fn check_sql(&self, path: &Path) -> Result<()> {
        if matches!(self.binding.get(), Some(Some(_))) {
            drop(self.checked_sql(path)?);
        }
        Ok(())
    }

    pub(super) fn begin_sql(&self, path: &Path) -> Result<MutexGuard<'_, SqlPublication>> {
        let mut state = self.checked_sql(path)?;
        *state = SqlPublication::Uncertain;
        Ok(state)
    }

    pub(super) fn hold_sql(&self) {
        *self.sql.lock() = SqlPublication::Uncertain;
    }

    pub(super) fn sql_committed(&self, version: Version) {
        *self.sql.lock() = SqlPublication::Committed(version);
    }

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
        digest: Option<&Sha256>,
        mut file: File,
        body: Vec<u8>,
    ) -> Result<Version> {
        let original = file.metadata()?;
        let before = Version::from(original.clone());
        if expected.map_or(before.size != 0, |v| v != before) || version(path)? != Some(before) {
            return Err(changed!("before write"));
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
            return Err(changed!("append size"));
        }
        self.sync(file)?;
        let current = version(path)?.ok_or(changed!("missing after sync"))?;
        if current != after {
            self.confirm_drift(path, &original, proof, digest, current)?;
        }
        *pending = None;
        Ok(current)
    }

    // Only after a successful sync AND close. A timestamp can move between
    // write_all's fstat and the publication check. Under the same exclusive
    // selection, prove every byte of the original cut plus our exact line,
    // then sync and close once more. Never retry the mutation or bless growth.
    fn confirm_drift(
        &self,
        path: &Path,
        original: &Metadata,
        proof: &mut Uncertain,
        digest: Option<&Sha256>,
        current: Version,
    ) -> Result<()> {
        let written = proof.written.ok_or(changed!("missing write proof"))?;
        let private = |m: &Metadata| {
            m.is_file()
                && m.nlink() == 1
                && m.mode() & 0o7777 == 0o600
                && m.uid() == nix::unistd::geteuid().as_raw()
                && m.gid() == original.gid()
        };
        if (current.dev, current.ino, current.size) != (written.dev, written.ino, written.size)
            || !private(original)
            || !private(&path.symlink_metadata()?)
        {
            return Err(changed!("identity or privacy"));
        }
        let digest = digest.ok_or(changed!("missing prefix proof"))?;
        let file = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !private(&meta)
            || Version::from(meta) != current
            || !crate::store::journal::matches(&file, current.size, digest)?
            || Version::from(file.metadata()?) != current
            || version(path)? != Some(current)
        {
            return Err(changed!("confirmation bytes or version"));
        }
        // If this second barrier fails, recovery must re-sync the version
        // just authenticated, never accept a complete LF on its own.
        proof.written = Some(current);
        self.sync(file)?;
        let final_meta = path.symlink_metadata()?;
        if !private(&final_meta) || Version::from(final_meta) != current {
            return Err(changed!("confirmation sync"));
        }
        tracing::warn!(
            pid = std::process::id(),
            bytes = current.size,
            "Confirmed worker coordination journal bytes after timestamp change"
        );
        Ok(())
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
        let len = current
            .size
            .checked_sub(before.size)
            .ok_or(changed!("recovery size"))?;
        if (current.dev, current.ino) != (before.dev, before.ino)
            || proof.written.is_some_and(|v| v != current)
            || len > proof.body.len() as u64
            || version(path)? != Some(current)
        {
            return Err(changed!("recovery version"));
        }
        let mut bytes = vec![0; len as usize];
        file.read_exact_at(&mut bytes, before.size)?;
        if !proof.body.starts_with(&bytes) || Version::from(file.metadata()?) != current {
            return Err(changed!("recovery bytes"));
        }
        let complete = len == proof.body.len() as u64;
        if complete {
            self.sync(file)?;
        } else {
            files::close(file)?;
        }
        if version(path)? != Some(current) {
            return Err(changed!("recovery sync"));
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
        self.check_sql(&path(shared))?;
        Ok(pending)
    }
}

// A projection of the validated writer snapshot, retained even when the
// startup writer drops. Like TS, include creators and expired controllers.
// Writers take this out under pending and publish only after a successful
// selection/append. Uncertain writes and external edits force a disk lookup.
#[derive(Default)]
pub(super) struct Ownership {
    version: Option<Version>,
    sessions:
        std::collections::HashMap<String, std::collections::HashMap<String, [Option<String>; 2]>>,
}
impl Ownership {
    fn insert(&mut self, subject: &serde_json::Value) {
        let Some(id) = subject["resources"]["sessionId"].as_str() else {
            return;
        };
        let Some(key) = subject["subjectId"].as_str() else {
            return;
        };
        let controllers = [
            &subject["origin"]["creatorControllerId"],
            &subject["lease"]["controller"]["controllerId"],
        ]
        .map(|v| v.as_str().map(str::to_owned));
        self.sessions
            .entry(id.to_owned())
            .or_default()
            .insert(key.to_owned(), controllers);
    }

    pub(super) fn update(&mut self, before: &super::State, changes: &[serde_json::Value]) {
        for subject in changes {
            let Some(key) = subject["subjectId"].as_str() else {
                continue;
            };
            if let Some(old) = before.subjects.get(key)
                && let Some(id) = old["resources"]["sessionId"].as_str()
                && let Some(entries) = self.sessions.get_mut(id)
            {
                entries.remove(key);
                if entries.is_empty() {
                    self.sessions.remove(id);
                }
            }
        }
        // A transaction may contain more than one revision of a subject.
        // Match the writer's last-wins projection.
        let mut seen = std::collections::HashSet::new();
        for subject in changes.iter().rev() {
            if seen.insert(subject["subjectId"].as_str()) {
                self.insert(subject);
            }
        }
    }
}

impl Publication {
    pub(super) fn take_ownership(&self, stamp: Option<Version>, state: &super::State) -> Ownership {
        self.ownership
            .lock()
            .take()
            .filter(|o| o.version == stamp)
            .unwrap_or_else(|| {
                let mut ownership = Ownership::default();
                for subject in state.subjects.values() {
                    ownership.insert(subject);
                }
                ownership
            })
    }

    pub(super) fn publish_ownership(&self, mut index: Ownership, stamp: Option<Version>) {
        index.version = stamp;
        *self.ownership.lock() = Some(index);
    }

    pub(crate) fn evidence_ownership(
        &self,
        shared: &Shared,
        ids: &[String],
        controller: &str,
    ) -> Result<Option<bool>> {
        let pending = self.pending.lock();
        self.check_sql(&path(shared))?;
        if pending.is_some() {
            return Ok(None);
        }
        let index = self.ownership.lock();
        let Some(ownership) = index.as_ref() else {
            return Ok(None);
        };
        if sqlite::stamp(&path(shared))? != ownership.version {
            return Ok(None);
        }
        Ok(Some(ids.iter().any(|id| {
            ownership.sessions.get(id).is_some_and(|subjects| {
                subjects
                    .values()
                    .flatten()
                    .any(|s| s.as_deref() == Some(controller))
            })
        })))
    }
}
