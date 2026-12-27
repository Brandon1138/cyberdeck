//! One registry-owned writer. Selection, replay, repair, the whole mutation and
//! maintenance share the same SQLite transaction. Never run this on a Tokio worker.
mod checkpoint;
#[cfg(test)]
mod tests;

use super::{
    State,
    publication::{self, Publication, Uncertain},
    sqlite,
};
use crate::{
    jsjson::{self, Document},
    projection::{
        sessions::history::History,
        shared::{Cache, Shared},
    },
    store::{
        self, JournalFold, JournalSnapshot, StoreError, ValidatedJournal, files, lines,
        replay::Log, seen_ids::SeenIds, wire,
    },
};
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
    sql_receipts: sqlite::db::Receipts,
    lines: usize,
    retained: u64,
    startup: Option<store::Result<History>>,
}

impl Current {
    fn project(&mut self, row: &Document, sql: bool) {
        let projection = self.startup.get_or_insert_with(History::new);
        if let Ok(reader) = projection
            && let Err(error) = if sql {
                reader.sql_startup_row(row)
            } else {
                reader.startup_row(row)
            }
        {
            // Never publish a partial reader. Keep validating the authority
            // even if its disposable projection ran out of scratch space.
            *projection = Err(error);
        }
    }

    // SQL has no v1 auto-checkpoint budget. Keep audits in the canonical
    // log and receipt results behind independently verified addresses.
    fn apply_sql(&mut self, mut row: Document, digest: [u8; 32]) -> store::Result<()> {
        self.lines += 1;
        self.sql_receipts.index(&mut row, self.lines, digest)?;
        self.state.apply(row.into_value())?;
        Ok(())
    }

    fn apply(&mut self, row: Document) -> store::Result<()> {
        for entry in store::list(&row, "audits") {
            self.retained += wire::stringify(entry)?.len() as u64;
        }
        self.lines += 1;
        self.retained += self.state.apply(row.into_value())?;
        Ok(())
    }
}

impl State {
    pub(crate) fn notification_subject(&self, id: &str) -> Value {
        let Some(row) = self.subjects.get(id) else {
            return Value::Null;
        };
        let mut subject = projected(row, &["subjectId", "origin"]);
        subject["resources"] = projected(&row["resources"], &["sessionId"]);
        subject["lease"] = projected(&row["lease"], &["controller"]);
        subject
    }
}

struct Fold {
    path: PathBuf,
    loading: Arc<AtomicBool>,
}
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
        let row = Log::Coordination(&self.path).record(line, n, &mut current.ids)?;
        let row = Document(row);
        if self.loading.load(Ordering::Relaxed) {
            current.project(&row, false);
        }
        current.apply(row)
    }
}

struct Session {
    log: ValidatedJournal<Fold>,
    database: Option<sqlite::db::Database>,
    shadow: Option<sqlite::Shadow>,
    shadow_checked: bool,
    starting: bool,
    policy: checkpoint::Policy,
    published: Option<(Option<lines::Version>, Arc<Mutex<Current>>)>,
}

#[derive(Default)]
pub(crate) struct Writer {
    session: Mutex<Option<Session>>,
    pub(crate) activity: Mutex<Option<store::ActivityRecorder>>,
    pub(crate) feed: std::sync::OnceLock<std::sync::Weak<crate::methods::notify::Feed>>,
}

fn projected(row: &Value, fields: &[&str]) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|&k| row.get(k).map(|v| (k.to_owned(), v.clone())))
            .collect(),
    )
}

impl Writer {
    // The TS producer uses coordination.getSubject, not a second journal
    // replay. Lend only routing data from the last successful selection.
    // None requires ordinary replay. A validated missing id is Some(null).
    pub(crate) fn notification_subject(&self, id: &str) -> Option<Value> {
        let slot = self.session.lock();
        let session = slot.as_ref()?;
        let (stamp, state) = session.published.as_ref()?;
        if let Some(db) = &session.database {
            db.check().ok()?;
        }
        if sqlite::stamp(session.log.path()).ok()? != *stamp {
            return None;
        }
        Some(state.lock().state.notification_subject(id))
    }

    // Build the reader's private SQLite projection during the validated
    // startup scan. Discard a failed scan or replaced inode as one unit.
    pub(crate) fn startup(&self, shared: &Shared) -> Result<Option<Arc<Mutex<History>>>, Error> {
        let path = publication::path(shared);
        let loading = Arc::new(AtomicBool::new(true));
        *self.session.lock() = Some(Session {
            database: None,
            shadow: None,
            shadow_checked: false,
            starting: true,
            log: ValidatedJournal::new(
                &path,
                Fold {
                    path: path.clone(),
                    loading: loading.clone(),
                },
            ),
            policy: checkpoint::Policy::default(),
            published: None,
        });
        self.locked(&shared.ctx.state_dir, shared, |journal| {
            loading.store(false, Ordering::Relaxed);
            journal.session.starting = false;
            let mut reader = match journal.current.startup.take().unwrap_or_else(History::new) {
                Ok(reader) => reader,
                Err(StoreError::Sqlite(_)) => {
                    // Scratch failure must not prevent service initialization.
                    // Backfill reports a gap and reads can retry from the log.
                    shared.invalidate(Cache::Replay);
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            };
            if let Some(snapshot) = journal.first.as_ref() {
                reader.seal(snapshot, journal.session.log.validated_digest());
            }
            Ok(Some(shared.seed_replay(reader)))
        })
    }

    pub(crate) fn locked<T>(
        &self,
        state_dir: &Path,
        shared: &Shared,
        operation: impl FnOnce(&mut Journal<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        debug_assert_eq!(state_dir, shared.ctx.state_dir);
        let path = publication::path(shared);
        let mut slot = self.session.lock();
        let publication = shared.publication.get_or_init(Publication::default);
        let mut pending = publication.pending.lock();
        files::with_journal_exclusivity(&path, || {
            let selection = publication.bind(&path)?;
            publication.recover(shared, &path, &mut pending)?;
            // A panic or failed fold cannot leave behind partially advanced state.
            let mut session = slot
                .take()
                .filter(|s| s.log.path() == path)
                .unwrap_or_else(|| Session {
                    database: None,
                    shadow: None,
                    shadow_checked: false,
                    starting: false,
                    log: ValidatedJournal::new(
                        &path,
                        Fold {
                            path: path.clone(),
                            loading: Default::default(),
                        },
                    ),
                    policy: checkpoint::Policy::default(),
                    published: None,
                });
            if let Some(selection) = selection {
                // The broker's registry serializes decisions. The adjacent
                // v1 lock also excludes migration and cooperating old writers.
                let current = if let Some(db) = &session.database {
                    db.check()?;
                    let (version, current) = session.published.take().ok_or(store::corrupt())?;
                    if version != Some(db.version()) {
                        return Err(store::corrupt());
                    }
                    current
                } else {
                    let db = selection.open(&path)?;
                    let mut current = Current::default();
                    current.ids = db.validate_with_ids(|raw, _, row| {
                        if session.starting {
                            current.project(&row, true);
                        }
                        current.apply_sql(row, Sha256::digest(raw).into())
                    })?;
                    if let Some(reader) = &mut current.startup
                        && let Ok(history) = reader
                        && let Err(error) = history.sql_finish(&current.state)
                    {
                        *reader = Err(error);
                    }
                    if current.lines != db.len() {
                        return Err(store::corrupt());
                    }
                    publication.sql_committed(db.version());
                    session.database = Some(db);
                    Arc::new(Mutex::new(current))
                };
                let version = sqlite::stamp(&path)?;
                publication.check_sql(&path)?;
                let mut ownership = publication.take_ownership(version, &current.lock().state);
                let mut journal = Journal {
                    digest: None,
                    ownership: &mut ownership,
                    current: &mut current.lock(),
                    session: &mut session,
                    version,
                    publication,
                    pending: &mut pending,
                    first: None,
                    shared,
                    failed: Cell::new(false),
                    maintenance: false,
                };
                let result = operation(&mut journal);
                journal.current.state.events.finish_batch();
                if !journal.failed.get() {
                    publication.check_sql(&path)?;
                    let version = journal.version;
                    publication.publish_ownership(ownership, version);
                    session.published = Some((version, current.clone()));
                    *slot = Some(session);
                }
                return Ok(result);
            }
            // Fold::fold must regain exclusive access before validating or
            // extending the cached selection. Never carry it past a failure.
            let prior = session.published.take().and_then(|(version, _)| version);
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
            // Revalidate a live shadow after an independent v1 append,
            // repair or checkpoint, before mirroring another mutation.
            if !session.shadow_checked || (session.shadow.is_some() && prior != snapshot.version())
            {
                session.shadow_checked = true;
                session.shadow = sqlite::shadow_result(sqlite::Shadow::start(&path));
            }
            #[cfg(test)]
            publication
                .selections
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut ownership =
                publication.take_ownership(snapshot.version(), &current.lock().state);
            // Keep a proof for this entire selection, including a batch that
            // creates the file or repairs its mode (neither keeps a replay cache).
            // A torn suffix is in the scan digest but not the repaired file.
            let digest = if snapshot.has_tail() {
                None
            } else if snapshot.version().is_none() {
                Some(Sha256::new())
            } else {
                session.log.validated_digest()
            };
            let mut journal = Journal {
                digest,
                ownership: &mut ownership,
                current: &mut current.lock(),
                session: &mut session,
                version: snapshot.version(),
                publication,
                pending: &mut pending,
                first: Some(snapshot),
                shared,
                failed: Cell::new(false),
                maintenance: false,
            };
            let result = operation(&mut journal);
            journal.current.state.events.finish_batch();
            if !journal.failed.get() {
                if !journal.maintenance {
                    let version = journal.version;
                    publication.publish_ownership(ownership, version);
                    session.published = Some((version, current.clone()));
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
    digest: Option<Sha256>,
    ownership: &'a mut publication::Ownership,
    publication: &'a Publication,
    pending: &'a mut Option<Uncertain>,
    first: Option<JournalSnapshot>,
    shared: &'a Shared,
    failed: Cell<bool>,
    maintenance: bool,
}

impl Journal<'_> {
    pub(crate) fn state(&self) -> &State {
        &self.current.state
    }

    pub(crate) fn receipt_bytes(
        &self,
        key: &str,
    ) -> store::Result<Option<std::borrow::Cow<'_, str>>> {
        if let Some(db) = &self.session.database {
            if self.failed.get() {
                return Err(StoreError::Changed("Discarded SQL decision"));
            }
            return Ok(self
                .current
                .sql_receipts
                .get(db, key)
                .inspect_err(|_| {
                    // Never continue the batch, serve the cached view, or reuse
                    // this registry after a failed lookup of a proven receipt.
                    self.failed.set(true);
                    self.publication
                        .uncertain_sql
                        .store(true, Ordering::Release);
                })?
                .map(std::borrow::Cow::Owned));
        }
        Ok(self
            .state()
            .receipts
            .get(key)
            .map(|r| std::borrow::Cow::Borrowed(r.as_ref())))
    }

    #[cfg(test)]
    pub(crate) fn receipt_count(&self) -> usize {
        if self.session.database.is_some() {
            self.current.sql_receipts.len()
        } else {
            self.state().receipts.len()
        }
    }

    // A batch never crosses a SQLite release. A changed version (including
    // same-size edits), failed append, or checkpoint ends the batch early.
    pub(crate) fn can_continue(&self) -> bool {
        !self.failed.get()
            && !self.maintenance
            && sqlite::stamp(self.session.log.path()).is_ok_and(|v| v == self.version)
    }

    pub(crate) fn append(&mut self, transaction: Value) -> Result<(), Error> {
        let input = Document(transaction);
        if self.failed.get() {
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
        self.failed.set(true);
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
        let mut sql_digest = None;
        if let Some(db) = &mut self.session.database {
            let bytes = wire::stringify(&row)?;
            self.publication.check_sql(&path)?;
            // Arm before calling SQLite. An error (including after COMMIT)
            // cannot leak old cached answers or allow the batch to advance.
            self.publication
                .uncertain_sql
                .store(true, Ordering::Release);
            db.append(&row, bytes.as_bytes())?;
            sql_digest = Some(Sha256::digest(bytes).into());
            #[cfg(test)]
            if let Some(hook) = &*self.publication.after_sql_commit.lock() {
                hook()?;
            }
            self.version = Some(db.version());
            if sqlite::stamp(&path)? != self.version {
                return Err(StoreError::Changed("SQLite moved during commit").into());
            }
        } else {
            log.append_with(&row, None, |file, body| {
                // Extend only from the validated cut and our exact serialized
                // lines. A failed append discards this whole selection.
                if let Some(hash) = &mut self.digest {
                    hash.update(&body);
                }
                let after = self.publication.write(
                    self.pending,
                    &path,
                    self.version,
                    self.digest.as_ref(),
                    file,
                    body,
                )?;
                self.version = Some(after);
                Ok(self.version)
            })?;
            if let Some(mut shadow) = self.session.shadow.take() {
                self.session.shadow = sqlite::shadow_result((|| {
                    shadow.append(&path, &row, wire::stringify(&row)?.as_bytes())?;
                    Ok(Some(shadow))
                })());
            }
        }
        if self.session.database.is_some() {
            self.shared.sql_replay_commit(&row);
        } else {
            self.shared.invalidate(Cache::Replay);
        }
        self.ownership
            .update(&self.current.state, store::list(&row, "subjects"));
        // Only the canonical append path reaches here, after the durability
        // barrier. Project this delta against incoming and unchanged subjects.
        if let Some(recorder) = self.shared.coordination.activity.lock().as_mut() {
            recorder.committed(&row, &self.current.state.subjects);
        }
        if let Some(digest) = sql_digest {
            self.current.apply_sql(row, digest)?;
        } else {
            self.current.apply(row)?;
        }
        self.failed.set(false);
        // A maintenance failure cannot undo the just-fsynced mutation.
        if let Some(db) = &self.session.database {
            self.publication.sql_committed(db.version());
        } else if self.session.policy.consider(log.path(), 0) {
            // A successful checkpoint replaces the inode. Never carry the
            // old descriptor proof through another append in the batch.
            self.maintenance = true;
            if self.session.shadow.is_some() {
                self.session.shadow = sqlite::shadow_result(sqlite::Shadow::start(&path));
            }
            self.digest = None;
            self.version = lines::version(log.path()).ok().flatten();
        }
        Ok(())
    }
}
