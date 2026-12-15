//! One registry-owned writer. Selection, replay, repair, the whole mutation and
//! maintenance share the same SQLite transaction. Never run this on a Tokio worker.
mod checkpoint;
#[cfg(test)]
mod tests;

use super::State;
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
        let path = state_dir.join("orchestration/worker-coordination-v1.jsonl");
        let mut slot = self.0.lock();
        files::with_journal_exclusivity(&path, || {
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
            let mut journal = Journal {
                current: &mut current.lock(),
                session: &mut session,
                first: Some(snapshot),
                shared,
                failed: false,
            };
            let result = operation(&mut journal);
            if !journal.failed {
                *slot = Some(session);
            }
            Ok(result)
        })?
    }
}

pub(crate) struct Journal<'a> {
    current: &'a mut Current,
    session: &'a mut Session,
    first: Option<JournalSnapshot>,
    shared: &'a Shared,
    failed: bool,
}

impl Journal<'_> {
    pub(crate) fn state(&self) -> &State {
        &self.current.state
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
            } else {
                log.assert_current(&snapshot)?;
            }
        }
        log.append(&row, None)?;
        self.shared.invalidate(Cache::Replay);
        self.current.apply(row)?;
        self.failed = false;
        // A maintenance failure cannot undo the just-fsynced mutation.
        self.session.policy.consider(log.path(), 0);
        Ok(())
    }
}
