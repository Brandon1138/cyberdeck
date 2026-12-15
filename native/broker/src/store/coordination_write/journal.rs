//! One registry-owned writer. Selection, replay, repair, the whole mutation and
//! maintenance share the same SQLite transaction. Never run this on a Tokio worker.
mod checkpoint;
#[cfg(test)]
mod tests;

use super::{
    State,
    publication::{self, Publication, Uncertain},
};
use crate::{
    jsjson::{self, Document},
    projection::shared::{Cache, Shared},
    store::{
        self, JournalFold, JournalSnapshot, StoreError, ValidatedJournal, files, lines,
        replay::Log, seen_ids::SeenIds, wire,
    },
};
use parking_lot::Mutex;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0}")]
    Refused(String),
}

// The writer needs the latest per-key entries, all transaction identities,
// and byte counts of irreducible history. Audits stay on disk.
#[derive(Default)]
struct Current {
    state: State,
    ids: SeenIds,
    lines: usize,
    retained: u64,
}

impl Current {
    fn apply(&mut self, row: Document) -> store::Result<()> {
        for entry in store::list(&row, "audits") {
            self.retained += wire::stringify(entry)?.len() as u64;
        }
        self.lines += 1;
        self.retained += self.state.apply(row.into_value())?;
        Ok(())
    }
}

struct Fold(PathBuf);
impl JournalFold for Fold {
    type State = Arc<Mutex<Current>>;

    fn fold(&self, state: &mut Self::State, line: &str, n: usize) -> store::Result<()> {
        let current = Arc::get_mut(state)
            .ok_or(StoreError::Changed("Busy writer replay"))?
            .get_mut();
        // Own successful writes were already applied under the lock. ValidatedJournal
        // only advances such a batch after verifying SHA-256 over *all* bytes incl.
        // its suffix. An external change or mismatch starts with a new Current.
        if n <= current.lines {
            return Ok(());
        }
        let row = Log::Coordination(&self.0).record(line, n, &mut current.ids)?;
        current.apply(Document(row))
    }
}

struct Session {
    log: ValidatedJournal<Fold>,
    policy: checkpoint::Policy,
}

#[derive(Default)]
pub(crate) struct Writer(Mutex<Option<Session>>);

impl Writer {
    pub(crate) fn locked<T>(
        &self,
        state_dir: &Path,
        shared: &Shared,
        operation: impl FnOnce(&mut Journal<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        debug_assert_eq!(state_dir, shared.ctx.state_dir);
        let path = publication::path(shared);
        let mut slot = self.0.lock();
        let publication = shared.publication.get_or_init(Publication::default);
        let mut pending = publication.pending.lock();
        files::with_journal_exclusivity(&path, || {
            publication.recover(shared, &path, &mut pending)?;
            // A panic or failed fold cannot leave behind partially advanced state.
            let mut session = slot
                .take()
                .filter(|s| s.log.path() == path)
                .unwrap_or_else(|| Session {
                    log: ValidatedJournal::new(&path, Fold(path.clone())),
                    policy: checkpoint::Policy::default(),
                });
            let (mut current, mut snapshot) = session.log.read_snapshot(Arc::clone)?;
            let retained = current.lock().retained;
            if session.policy.consider(&path, retained)
                && lines::version(&path)? != snapshot.version()
            {
                // Checkpoint chmod, rename or interference invalidates the old
                // validation token. Do not repair a suffix from the old inode.
                drop(current);
                (current, snapshot) = session.log.read_snapshot(Arc::clone)?;
            }
            #[cfg(test)]
            publication
                .selections
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut ownership =
                publication.take_ownership(snapshot.version(), &current.lock().state);
            let mut journal = Journal {
                ownership: &mut ownership,
                current: &mut current.lock(),
                session: &mut session,
                version: snapshot.version(),
                publication,
                pending: &mut pending,
                first: Some(snapshot),
                shared,
                failed: false,
                maintenance: false,
            };
            let result = operation(&mut journal);
            if !journal.failed {
                if !journal.maintenance {
                    let version = journal.version;
                    publication.publish_ownership(ownership, version);
                }
                *slot = Some(session);
            }
            Ok(result)
        })?
    }
}

pub(crate) struct Journal<'a> {
    current: &'a mut Current,
    session: &'a mut Session,
    version: Option<lines::Version>,
    ownership: &'a mut publication::Ownership,
    publication: &'a Publication,
    pending: &'a mut Option<Uncertain>,
    first: Option<JournalSnapshot>,
    shared: &'a Shared,
    failed: bool,
    maintenance: bool,
}

impl Journal<'_> {
    pub(crate) fn state(&self) -> &State {
        &self.current.state
    }

    // A batch never crosses a SQLite release. A changed version (including
    // same-size edits), failed append, or checkpoint ends the batch early.
    pub(crate) fn can_continue(&self) -> bool {
        !self.failed
            && !self.maintenance
            && lines::version(self.session.log.path()).is_ok_and(|v| v == self.version)
    }

    pub(crate) fn append(&mut self, transaction: Value) -> Result<(), Error> {
        let input = Document(transaction);
        if self.failed {
            return Err(StoreError::Changed("Journal requires replay after append failure").into());
        }
        // Zod strips extras, orders the keys and fills old missing arrays
        // before checking nested schema versions on a newly built envelope.
        let row = Document(
            wire::parse("coordination", &input)
                .map_err(|_| Error::Refused(wire::diagnostics("coordination", &input, false)))?,
        );
        if let Some(version) = jsjson::walk(&row)
            .filter_map(|v| v["schemaVersion"].as_f64())
            .find(|version| *version != 1.0)
        {
            let display = wire::stringify(&Value::from(version))?;
            return Err(StoreError::diagnostic(
                "SCHEMA_VERSION_UNSUPPORTED",
                format!("Unsupported worker coordination schema version {display}"),
                None,
            )
            .into());
        }

        let log = &mut self.session.log;
        let id = store::string(&row, "transactionId")?;
        self.failed = true;
        if !self.current.ids.insert(id)? {
            let n = self.current.lines + 1;
            return Err(StoreError::diagnostic(
                "DUPLICATE_TRANSACTION_ID",
                format!(
                    "Duplicate worker coordination transaction {id} in {} at line {n}",
                    log.path().display()
                ),
                Some(n),
            )
            .into());
        }

        // Do not change a torn file on read or refused mutation. Publish its
        // verified prefix atomically just before the first append under this lock.
        if let Some(snapshot) = self.first.take() {
            if snapshot.has_tail() {
                log.repair_tail(&snapshot)?;
                self.version = lines::version(log.path())?;
            } else {
                self.version = log.private_append_version(&snapshot)?;
            }
        }
        let path = log.path().to_owned();
        log.append_with(&row, None, |file, body| {
            let after = self
                .publication
                .write(self.pending, &path, self.version, file, body)?;
            self.version = Some(after);
            Ok(self.version)
        })?;
        self.shared.invalidate(Cache::Replay);
        self.ownership
            .update(&self.current.state, store::list(&row, "subjects"));
        self.current.apply(row)?;
        self.failed = false;
        // A maintenance failure cannot undo the just-fsynced mutation.
        if self.session.policy.consider(log.path(), 0) {
            // A successful checkpoint replaces the inode. Never carry the
            // old descriptor proof through another append in the batch.
            self.maintenance = true;
            self.version = lines::version(log.path()).ok().flatten();
        }
        Ok(())
    }
}
