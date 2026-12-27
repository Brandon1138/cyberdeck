//! Broker-owned v1 coordination store. The caller holds the broker and
//! coordination locks. Serialize every decision against this connection's
//! validated tip. On *any* failed append discard the decision, caches and
//! connection, reopen under those locks and reconcile before retrying.
mod private;
mod receipts;
mod rollback;
mod schema;
pub(crate) use receipts::Receipts;

use crate::{
    jsjson::Document,
    store::{self, Result, files, lines::Version, replay::Log, seen_ids::SeenIds, wire},
};
use private::{same_file, stable, stamp};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use schema::Tip;
use serde_json::Value;
use std::{
    cell::Cell,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};
use uuid::Uuid;

// Readers of an existing publication must observe a clean generation. Only
// a fresh owner opening the database can reconcile a rollback journal.
pub(super) fn committed_stamp(path: &Path) -> Result<Version> {
    stamp(path, false)
}

pub(crate) struct Database {
    db: Connection,
    path: PathBuf,
    id: Uuid,
    version: Version,
    data_version: i64,
    tip: Tip,
    reader: bool,
    validated: Cell<bool>,
}

impl Database {
    /// Import only committed LF-delimited rows. Do not consume archives,
    /// transcode invalid UTF-8, normalize CRLF, or change the source file.
    pub(crate) fn create(path: &Path, id: Uuid, source: &Path) -> Result<Self> {
        // Pin the source first. In particular its descriptor must never
        // alias a database inode already locked by SQLite.
        stable(path != source)?;
        let input = private::source(source)?;
        let before = private::create(path)?;
        let (mut db, opened) = private::connect(path, private::Access::Create)?;
        stable(before == opened)?;
        // Only a fresh, empty generation. Existing v1 stores retain their
        // original page size, including the 4 KiB generations.
        const PAGE: i64 = 8192;
        db.pragma_update(None, "page_size", PAGE)?;
        stable(db.query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))? == PAGE)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        schema::initialize(&tx)?;
        let mut tip = Tip::empty(id);
        let original = if let Some((file, version)) = input {
            let mut input = BufReader::with_capacity(64 * 1024, file);
            let mut bytes = Vec::new();
            let mut seen = SeenIds::default();
            while input.read_until(b'\n', &mut bytes)? != 0 && bytes.pop() == Some(b'\n') {
                let line = std::str::from_utf8(&bytes).map_err(|_| store::corrupt())?;
                let row =
                    Document(Log::Coordination(source).record(line, tip.seq + 1, &mut seen)?);
                tip.insert(&tx, &row, &bytes)?;
                bytes.clear();
            }
            stable(Version::from(input.get_ref().metadata()?) == version)?;
            files::close(input.into_inner())?;
            Some(version)
        } else {
            None
        };
        stable(private::version(source)? == original)?;
        tip.record_import(&tx, id)?;
        same_file(before, stamp(path, true)?)?;
        tx.commit()?;
        files::sync_and_close(File::open(private::parent(path)?)?)?;
        let version = stamp(path, false)?;
        same_file(before, version)?;
        stable(private::version(source)? == original)?;
        let database = Self::attach(db, path, id, version, false)?;
        stable(database.tip == tip)?;
        database.validated.set(true);
        Ok(database)
    }

    pub(crate) fn open(path: &Path, id: Uuid) -> Result<Self> {
        let (db, version) = private::connect(path, private::Access::Writer(id))?;
        Self::attach(db, path, id, version, false)
    }

    pub(crate) fn reader(path: &Path, id: Uuid) -> Result<Self> {
        let (db, version) = private::connect(path, private::Access::Reader)?;
        Self::attach(db, path, id, version, true)
    }

    fn attach(
        db: Connection,
        path: &Path,
        id: Uuid,
        version: Version,
        reader: bool,
    ) -> Result<Self> {
        let tx = db.unchecked_transaction()?;
        schema::verify_schema(&tx, id)?;
        private::exact_size(&tx, version)?;
        let tip = Tip::read(&tx)?;
        let data_version = private::data_version(&tx)?;
        tx.commit()?;
        stable(stamp(path, false)? == version)?;
        Ok(Self {
            db,
            path: path.to_owned(),
            id,
            version,
            data_version,
            tip,
            reader,
            validated: Cell::new(false),
        })
    }

    pub(crate) fn version(&self) -> Version {
        self.version
    }

    pub(crate) fn len(&self) -> usize {
        self.tip.seq
    }

    pub(crate) fn close(self) -> Result<()> {
        self.db.close().map_err(|(_, error)| error)?;
        stable(stamp(&self.path, false)? == self.version)
    }

    fn current(&self) -> Result<()> {
        stable(
            stamp(&self.path, false)? == self.version
                && private::data_version(&self.db)? == self.data_version
                && Tip::read(&self.db)? == self.tip,
        )
    }

    pub(crate) fn check(&self) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        self.current()?;
        tx.commit()?;
        stable(stamp(&self.path, false)? == self.version)
    }

    /// Discard all visitor output on error, including failures reported
    /// *after* the final row. No callbacks may publish partial results.
    pub(crate) fn validate(&self, mut visit: impl FnMut(&str, usize) -> Result<()>) -> Result<()> {
        self.validate_rows(|raw, n, _| visit(raw, n))
    }

    pub(crate) fn validate_rows(
        &self,
        visit: impl FnMut(&str, usize, Document) -> Result<()>,
    ) -> Result<()> {
        self.validate_with_ids(visit).map(drop)
    }

    pub(in crate::store::coordination_write) fn validate_with_ids(
        &self,
        visit: impl FnMut(&str, usize, Document) -> Result<()>,
    ) -> Result<SeenIds> {
        self.validated.set(false);
        let tx = self.db.unchecked_transaction()?;
        self.current()?;
        let ids = schema::validate(&tx, &self.path, self.id, self.tip, visit)?;
        self.current()?;
        tx.commit()?;
        stable(stamp(&self.path, false)? == self.version)?;
        self.validated.set(true);
        Ok(ids)
    }

    /// New writes have already passed the decision layer's v1 wire decoder,
    /// mutation/receipt checks and nested version checks. Require that the
    /// exact encoded bytes match the row used to update the projections.
    pub(crate) fn append(&mut self, row: &Value, raw: &[u8]) -> Result<()> {
        self.append_canonical(row, Some(raw)).map(drop)
    }

    // Return exactly the bytes stored in history. Shadow replication must
    // additionally match the already published JSONL encoding byte for byte.
    pub(in crate::store::coordination_write) fn append_canonical(
        &mut self,
        row: &Value,
        expected: Option<&[u8]>,
    ) -> Result<String> {
        stable(!self.reader && self.validated.replace(false))?;
        let raw = wire::stringify(row)?;
        store::require(expected.is_none_or(|bytes| raw.as_bytes() == bytes))?;
        // BEGIN IMMEDIATE can itself trigger hot-journal recovery. Only
        // open() may recover an interrupted transaction under ownership.
        stable(stamp(&self.path, false)? == self.version)?;
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        self.current()?;
        let mut next = self.tip;
        next.insert(&tx, row, raw.as_bytes())?;
        next.publish(&tx)?;
        same_file(self.version, stamp(&self.path, true)?)?;
        #[cfg(test)]
        if interrupt(row, "unflushed") {
            std::process::exit(86);
        }
        #[cfg(test)]
        if interrupt(row, "before") {
            tx.cache_flush()?;
            std::process::exit(87);
        }
        tx.commit()?;
        #[cfg(test)]
        if interrupt(row, "after") {
            std::process::exit(88);
        }
        let version = stamp(&self.path, false)?;
        same_file(self.version, version)?;
        // Pin one post-commit snapshot across the geometry, version and tip checks.
        let verify = self.db.unchecked_transaction()?;
        private::exact_size(&verify, version)?;
        stable(
            private::data_version(&verify)? == self.data_version && Tip::read(&verify)? == next,
        )?;
        verify.commit()?;
        stable(stamp(&self.path, false)? == version)?;
        self.tip = next;
        self.version = version;
        self.validated.set(true);
        Ok(raw)
    }
}

#[cfg(test)]
fn interrupt(row: &Value, when: &str) -> bool {
    std::env::var("CD_TEST_COORD_SQLITE_INTERRUPT").is_ok_and(|v| v == when)
        && std::env::var("CD_TEST_COORD_SQLITE_TRANSACTION")
            .is_ok_and(|id| row["transactionId"] == id)
}

#[cfg(test)]
mod tests;
