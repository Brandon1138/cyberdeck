use super::lines::{Version, version};
use super::{JournalFold, Result, StoreError, ValidatedJournal, require, string, wire};
use indexmap::IndexMap;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[path = "session_write_compact.rs"]
mod compact;
#[path = "session_write.rs"]
mod writer;

const FIELDS: [&str; 2] = ["providerInstructions", "launchRecord"];
const CHANGED: StoreError = StoreError::Changed("Session catalog changed");
const SAMPLE_ID: &str = "00000000-0000-4000-8000-000000000000";
const SAMPLE_TIME: &str = "2000-01-01T00:00:00.000Z";

pub(super) fn timestamp() -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    time::OffsetDateTime::now_utc()
        .format(fmt)
        .expect("UTC format")
}

#[derive(Default)]
struct Checkpoint {
    start: u64,
    seed: String,
    end: u64,
    hash: String,
}
impl Checkpoint {
    fn next(&self, body: &[u8]) -> Arc<Self> {
        let mut digest = Sha256::new();
        digest.update(&self.hash);
        digest.update(body);
        digest.update(b"\n");
        Arc::new(Self {
            start: self.end,
            seed: self.hash.clone(),
            end: self.end + body.len() as u64 + 1,
            hash: hex::encode(digest.finalize()),
        })
    }
}
type Evidence = [Arc<Checkpoint>; 2];

#[derive(Default)]
pub struct Catalog {
    latest: IndexMap<String, Entry>,
    tail: Arc<Checkpoint>,
    lines: usize,
}
struct Entry {
    record: Value,
    hashes: [Option<String>; 2],
    evidence: Evidence,
}

fn normalize(record: &Value) -> Result<Value> {
    // Use the ordinary, inline SessionRecord schema (including key order and
    // defaults), never the union that admits pre-encoded references.
    let mut row =
        json!({"eventId":SAMPLE_ID,"persistedAt":SAMPLE_TIME,"recordType":"session.snapshot"});
    row["record"] = crate::jsjson::clone_value(record);
    let doc = crate::jsjson::Document(row);
    let data = wire::parse("legacy", &doc)?["record"].take();
    Ok(data)
}

impl Catalog {
    fn apply(&mut self, raw: crate::jsjson::Document) -> Result<()> {
        if raw["recordType"] == "session.deleted" {
            let deletion = wire::parse("deletion", &raw)?;
            self.latest.shift_remove(string(&deletion, "sessionId")?);
            return Ok(());
        }
        let v2 = raw["schemaVersion"].as_f64() == Some(2.0);
        let mut record = if v2 {
            wire::parse("snapshot", &raw)?["snapshot"].take()
        } else {
            wire::parse("legacy", &raw)?["record"].take()
        };
        let id = string(&record, "id")?.to_owned();
        let mut hashes = [None, None];
        let mut evidence = [self.tail.clone(), self.tail.clone()];
        // Each field can refer to a different definition. Omission clears
        // both the value and digest, including across delete/reinsert.
        for (i, key) in FIELDS.into_iter().enumerate() {
            if let Some(expected) = record[key]["sha256"].as_str() {
                let old = self.latest.get_mut(&id).ok_or_else(super::corrupt)?;
                require(old.record.get(key).is_some())?;
                let hash = match old.hashes[i].take() {
                    Some(hash) => hash,
                    None => wire::digest(wire::stringify(&old.record[key])?),
                };
                require(hash == expected)?;
                record[key] = old.record[key].take();
                hashes[i] = Some(hash);
                evidence[i] = old.evidence[i].clone();
            }
        }
        self.latest.insert(
            id,
            Entry {
                record,
                hashes,
                evidence,
            },
        );
        Ok(())
    }
}
struct CatalogFold;
impl JournalFold for CatalogFold {
    type State = Catalog;
    fn fold(&self, state: &mut Catalog, line: &str, number: usize) -> Result<()> {
        state.lines = number;
        state.tail = state.tail.next(line.as_bytes());
        if wire::trim(line).is_empty() {
            return Ok(());
        }
        crate::jsjson::document(line)
            .map_err(StoreError::from)
            .and_then(|row| state.apply(row))
            .map_err(|_| StoreError::Record {
                code: "Invalid session catalog record",
                line: number,
            })
    }
}

fn encode(id: &str, at: &str, record: &Value) -> Result<Vec<u8>> {
    wire::line(&json!({"schemaVersion":2,"recordType":"session.snapshot",
        "eventId":id,"persistedAt":at,"snapshot":record}))
}

struct Fingerprint {
    hash: String,
    fields: [Option<String>; 2],
    bytes: u64,
}
impl Fingerprint {
    fn of(record: &Value, hash: String) -> Result<Self> {
        let mut fields = [None, None];
        for (i, key) in FIELDS.into_iter().enumerate() {
            if let Some(v) = record.get(key) {
                fields[i] = Some(wire::digest(wire::stringify(v)?));
            }
        }
        Ok(Self {
            hash,
            fields,
            bytes: encode(SAMPLE_ID, SAMPLE_TIME, record)?.len() as u64,
        })
    }
}

struct Indexed {
    data: Fingerprint,
    evidence: Evidence,
    checked_at: u64,
}
impl Indexed {
    fn earliest(&self) -> &Checkpoint {
        let [a, b] = &self.evidence;
        if a.start < b.start { a } else { b }
    }
}
struct Index {
    file: Option<Version>,
    lines: usize,
    private: bool,
    tail: Arc<Checkpoint>,
    entries: IndexMap<String, Indexed>,
    live: u64,
    validated: bool,
}
impl Index {
    fn bytes(&self) -> u64 {
        self.file.map_or(0, |v| v.size)
    }
    fn hash(&self, id: &str) -> Option<&str> {
        self.entries.get(id).map(|e| e.data.hash.as_str())
    }
    fn live_after(&self, id: &str, next: Option<&Fingerprint>) -> u64 {
        self.live - self.entries.get(id).map_or(0, |e| e.data.bytes) + next.map_or(0, |e| e.bytes)
    }
    fn new(c: &Catalog, file: Option<Version>, private: bool) -> Result<Self> {
        let mut index = Self {
            file,
            lines: c.lines,
            private,
            tail: c.tail.clone(),
            entries: IndexMap::new(),
            live: 0,
            validated: true,
        };
        for (id, entry) in &c.latest {
            let hash = wire::digest(wire::stringify(&entry.record)?);
            let data = Fingerprint::of(&entry.record, hash)?;
            index.live += data.bytes;
            index.entries.insert(
                id.clone(),
                Indexed {
                    data,
                    evidence: entry.evidence.clone(),
                    checked_at: index.bytes(),
                },
            );
        }
        Ok(index)
    }
}

/// A single owner serializes all reads, appends, durability retries and
/// compactions. Keep this store across requests under the registry writer lock.
pub struct SessionStore {
    journal: ValidatedJournal<CatalogFold>,
    index: Option<Index>,
    synced: Option<Version>,
    needs_sync: bool,
    retry_at: Option<Instant>,
}

impl SessionStore {
    pub fn new(state: &Path) -> Self {
        Self {
            journal: ValidatedJournal::new(state.join("sessions/catalog.jsonl"), CatalogFold),
            index: None,
            synced: None,
            needs_sync: false,
            retry_at: None,
        }
    }
    pub(crate) fn state_dir(&self) -> &Path {
        self.path()
            .parent()
            .and_then(Path::parent)
            .expect("sessions/catalog.jsonl")
    }
    fn path(&self) -> &Path {
        self.journal.path()
    }
    fn check(&self, expected: Option<Version>) -> Result<()> {
        if version(self.path())? != expected {
            return Err(CHANGED);
        }
        Ok(())
    }
    fn run<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.needs_sync {
            self.sync_existing(version(self.path())?, None)?;
            self.needs_sync = false;
        }
        let result = f(self);
        if result.is_err() {
            self.index = None;
        }
        result
    }
    fn read(&mut self, include_records: bool) -> Result<Vec<Value>> {
        use std::os::unix::fs::PermissionsExt;
        let meta = super::files::optional(self.path().metadata())?;
        let private = meta
            .as_ref()
            .is_none_or(|m| m.permissions().mode() & 0o7777 == 0o600);
        let before = meta.map(Version::from);
        let rebuild = self
            .index
            .as_ref()
            .is_none_or(|i| !i.validated || i.file != before);
        let (rows, index) = self.journal.read_selected(|c| {
            let rows = if include_records {
                c.latest.values().map(|e| e.record.clone()).collect()
            } else {
                vec![]
            };
            (rows, rebuild.then(|| Index::new(c, before, private)))
        })?;
        self.check(before)?;
        if let Some(index) = index {
            self.index = Some(index?);
        }
        Ok(rows)
    }
    fn current(&mut self) -> Result<Index> {
        let file = version(self.path())?;
        if self.index.as_ref().is_none_or(|i| i.file != file) {
            self.read(false)?;
        }
        self.index.take().ok_or(CHANGED)
    }
    /// Keep fingerprints, reference-chain proofs and sync/backoff state.
    /// Startup retention and evidence need no second copy of launch data.
    pub(super) fn release_records(&mut self) {
        self.journal.release_projection();
    }

    pub(super) fn visible_ids(&mut self) -> Result<std::collections::HashSet<String>> {
        self.run(|s| {
            s.read(false)?;
            Ok(s.index
                .as_ref()
                .ok_or(CHANGED)?
                .entries
                .keys()
                .cloned()
                .collect())
        })
    }

    pub fn load(&mut self) -> Result<Vec<Value>> {
        self.run(|s| s.read(true))
    }

    pub(super) fn recheck_evidence(&self) -> Result<()> {
        self.journal.recheck_cut()
    }

    /// Evidence does not build the writer's fingerprint index or claim a
    /// current version. Still validate all rows including unselected chains.
    pub(super) fn evidence(
        &mut self,
        ids: &std::collections::HashSet<String>,
    ) -> Result<Vec<Value>> {
        self.journal.read_cut(|catalog| {
            catalog
                .latest
                .iter()
                .filter(|(id, _)| ids.contains(*id))
                .map(|(_, entry)| entry.record.clone())
                .collect()
        })
    }
}
