use super::{
    InstructionTargetIndex, JsonlOffsetReader, Result, StoreError, WorkerLedgerStore, list,
    merge_worker_ledgers, number, string, wire,
};
use crate::jsjson;
use indexmap::{IndexMap, IndexSet};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub fn parse_thread_event(line: &str) -> Option<Value> {
    wire::parse("thread", &*crate::jsjson::document(line).ok()?).ok()
}

#[derive(Clone, Copy)]
struct Location {
    cursor: u64,
    offset: u64,
    bytes: usize,
}
#[derive(Default)]
struct Locations {
    all: Vec<Location>,
    sessions: HashMap<String, Vec<Location>>,
    unordered: bool,
}
impl Locations {
    fn add(&mut self, line: &str, offset: u64, bytes: usize) -> Result<()> {
        if let Some(row) = parse_thread_event(line).map(jsjson::Document) {
            let cursor = number(&row, "cursor");
            if self.all.last().is_some_and(|p| p.cursor >= cursor) {
                self.unordered = true;
            }
            let loc = Location {
                cursor,
                offset,
                bytes,
            };
            self.all.push(loc);
            self.sessions
                .entry(string(&row, "sessionId")?.to_owned())
                .or_default()
                .push(loc);
        }
        Ok(())
    }
    fn select(&self, after: u64, session: Option<&str>) -> &[Location] {
        let rows = match session {
            None => self.all.as_slice(),
            Some(s) => self.sessions.get(s).map_or(&[][..], Vec::as_slice),
        };
        let start = if self.unordered {
            0
        } else {
            rows.partition_point(|p| p.cursor <= after)
        };
        &rows[start..]
    }
}

#[derive(Default)]
pub struct ThreadSegmentIndex {
    segments: HashMap<PathBuf, (JsonlOffsetReader, Locations)>,
}
impl ThreadSegmentIndex {
    pub fn read(
        &mut self,
        paths: &[PathBuf],
        after: u64,
        limit: usize,
        session: Option<&str>,
    ) -> Result<Value> {
        self.segments.retain(|p, _| paths.contains(p));
        // An early read error must also release previously collected event.data safely.
        let mut page = jsjson::Document(json!({"events":[],"nextCursor":after}));
        let events = page["events"].as_array_mut().ok_or_else(super::corrupt)?;
        for path in paths {
            if events.len() >= limit {
                break;
            }
            let (reader, locations) = self.segments.entry(path.clone()).or_default();
            reader.scan(
                path,
                locations,
                |s| *s = Locations::default(),
                Locations::add,
            )?;
            let mut selected = locations
                .select(after, session)
                .iter()
                .filter(|loc| loc.cursor > after)
                .take(limit - events.len())
                .peekable();
            if selected.peek().is_none() {
                continue;
            }
            let file = File::open(path)?;
            for loc in selected {
                let mut bytes = vec![0; loc.bytes];
                let row = (file.read_at(&mut bytes, loc.offset)? == loc.bytes)
                    .then(|| parse_thread_event(&String::from_utf8_lossy(&bytes)))
                    .flatten();
                let Some(row) = row.map(jsjson::Document).filter(|r| {
                    r["cursor"] == loc.cursor && session.is_none_or(|s| r["sessionId"] == s)
                }) else {
                    self.segments.remove(path);
                    return Err(StoreError::Changed("Transcript index changed during read"));
                };
                events.push(row.into_value());
            }
        }
        let next = events.last().map_or(after, |row| number(row, "cursor"));
        page["nextCursor"] = next.into();
        Ok(page.into_value())
    }
}

#[derive(Default)]
struct Ledger {
    completed: f64,
    canonical: f64,
    through: Option<String>,
    native: Option<jsjson::Document>,
    turns: VecDeque<jsjson::Document>,
}
impl Ledger {
    fn add(&mut self, row: &Value) {
        let data = &row["data"];
        self.completed = self
            .completed
            .max(data["turnNumber"].as_f64().unwrap_or_default());
        if data["transport"] == "provider-native" {
            self.canonical += 1.0;
            self.native = Some(jsjson::Document(jsjson::clone_value(row)));
            if let Some(at) = data["providerOccurredAt"].as_str()
                && self
                    .through
                    .as_deref()
                    .is_none_or(|p| jsjson::utf16_units(p).lt(jsjson::utf16_units(at)))
            {
                self.through = Some(at.into());
            }
        }
        self.canonical = self
            .canonical
            .max(data["canonicalTurns"].as_f64().unwrap_or_default());
        if self.turns.len() >= 64 {
            self.turns.pop_front();
        }
        self.turns
            .push_back(jsjson::Document(jsjson::clone_value(row)));
    }
    fn value(self) -> Value {
        let mut row = json!({"completedTurns":jsjson::number(self.completed),"canonicalTurns":jsjson::number(self.canonical)});
        row["turns"] = Value::Array(
            self.turns
                .into_iter()
                .map(jsjson::Document::into_value)
                .collect(),
        );
        if let Some(v) = self.native {
            row["lastNativeTurn"] = v.into_value();
        }
        if let Some(v) = self.through {
            row["providerOccurredThrough"] = v.into();
        }
        row
    }
}
#[derive(Default)]
struct Metadata {
    cursor: u64,
    retired: HashSet<String>,
    targets: InstructionTargetIndex,
    ledgers: IndexMap<String, Ledger>,
    hydrated: HashMap<String, jsjson::Document>,
    initial: HashMap<String, Value>,
    // TS refreshes the insertion order of a duplicate semantic id.
    // A native ordinal stays claimed even if a duplicate semantic id
    // prevents its turn from changing the completion ledger.
    native_ordinals: HashSet<Arc<str>>,
    native_order: VecDeque<Arc<str>>,
    seen: HashMap<String, u64>,
    order: BTreeMap<u64, String>,
    index: u64,
}
impl Metadata {
    fn remember(&mut self, row: jsjson::Document) -> Result<()> {
        let session = string(&row, "sessionId")?;
        self.cursor = self.cursor.max(number(&row, "cursor"));
        let data = &row["data"];
        if row["kind"] == "lifecycle" && data["turnLedgerRetired"] == true {
            self.retired.insert(session.into());
            self.ledgers.shift_remove(session);
            self.targets.remove(session);
            self.initial.remove(session);
        }
        if self.retired.contains(session) {
            return Ok(());
        }
        self.targets.observe(&row);
        if row["kind"] == "prompt" && data["initial"] == true && data["instructionId"].is_string() {
            let mut initial = json!({"id":data["instructionId"]});
            if row.get("text").is_some() && data.get("storageOriginalLength").is_none() {
                initial["text"] = row["text"].clone();
            }
            self.initial.insert(session.into(), initial);
        }
        if data["transport"] == "provider-native"
            && let Some(provider) = data["provider"].as_str()
            && let Some(ordinal) = data["turnNumber"].as_u64()
        {
            let key: Arc<str> = format!("{session}:{provider}:{ordinal}").into();
            if self.native_ordinals.insert(key.clone()) {
                self.native_order.push_back(key);
                if self.native_order.len() > 100_000
                    && let Some(first) = self.native_order.pop_front()
                {
                    self.native_ordinals.remove(&first);
                }
            }
        }
        if let Some(id) = data["semanticTurnId"].as_str() {
            let key = format!("{session}:{id}");
            if row["kind"] == "turn"
                && data["turnNumber"].is_number()
                && !self.seen.contains_key(&key)
            {
                self.ledgers.entry(session.into()).or_default().add(&row);
            }
            self.index += 1;
            if let Some(old) = self.seen.insert(key.clone(), self.index) {
                self.order.remove(&old);
            }
            self.order.insert(self.index, key);
            if self.order.len() > 100_000
                && let Some((_, key)) = self.order.pop_first()
            {
                self.seen.remove(&key);
            }
        }
        Ok(())
    }
}

#[path = "../methods/sessions/receipts.rs"]
mod receipts;

pub struct ThreadTranscriptStore {
    paths: Vec<PathBuf>,
    segments: ThreadSegmentIndex,
    ledgers: WorkerLedgerStore,
    metadata: Option<Metadata>,
    pub rejected_ledgers: HashMap<String, &'static str>,
}
impl ThreadTranscriptStore {
    pub fn new(state: &Path) -> Self {
        Self::with_retention(state, 3)
    }
    pub fn writable(state: &Path) -> Self {
        let mut store = Self::new(state);
        store.ledgers.enable_writes();
        store
    }
    pub fn with_retention(state: &Path, retained: usize) -> Self {
        let dir = state.join("threads");
        let mut paths: Vec<_> = (1..=retained.max(1))
            .rev()
            .map(|n| dir.join(format!("semantic-transcript.{n}.jsonl")))
            .collect();
        paths.push(dir.join("semantic-transcript.jsonl"));
        Self {
            paths,
            segments: ThreadSegmentIndex::default(),
            ledgers: WorkerLedgerStore::new(state),
            metadata: None,
            rejected_ledgers: HashMap::new(),
        }
    }
    pub fn read(&mut self, id: &str, after: u64, limit: usize) -> Result<Value> {
        self.init()?;
        self.segments
            .read(&self.paths, after, limit.clamp(1, 1000), Some(id))
    }
    pub fn changes(&mut self, after: u64, limit: usize) -> Result<Value> {
        self.init()?;
        self.segments
            .read(&self.paths, after, limit.clamp(1, 2000), None)
    }
    /// Metadata uses readline semantics (including a valid final line without
    /// LF). Page queries above only use newline-committed locations.
    pub fn init(&mut self) -> Result<()> {
        if self.metadata.is_some() {
            return Ok(());
        }
        let mut metadata = Metadata::default();
        for path in &self.paths {
            super::transcript_lines::visit_lines(path, |line| {
                if let Some(row) = parse_thread_event(line) {
                    metadata.remember(jsjson::Document(row))?;
                }
                Ok(true)
            })?;
        }
        // Match startup's hydration sweep, in first observation order. Only
        // publish the snapshot after all reads (including I/O checks) succeed.
        let sessions: IndexSet<_> = metadata
            .ledgers
            .keys()
            .cloned()
            .chain(metadata.targets.session_ids().map(str::to_owned))
            .collect();
        let mut rejected = HashMap::new();
        for id in sessions {
            metadata.hydrate(&id, &self.ledgers, &mut rejected)?;
        }
        self.rejected_ledgers = rejected;
        self.metadata = Some(metadata);
        Ok(())
    }
    pub fn latest_cursor(&mut self) -> Result<u64> {
        self.init()?;
        Ok(self.metadata.as_ref().map_or(0, |m| m.cursor))
    }
    pub fn initial_instruction(&mut self, id: &str) -> Result<Option<Value>> {
        self.init()?;
        Ok(self
            .metadata
            .as_ref()
            .and_then(|m| m.initial.get(id))
            .cloned())
    }
    /// Include durable semantic IDs that have aged out of the 64-turn ledger.
    pub fn refresh_native(
        &mut self,
        reader: &mut super::NativeTranscriptReader,
        now: &str,
    ) -> Result<()> {
        let session = reader.session_id().to_owned();
        let ledger = jsjson::Document(self.read_completion_ledger(&session)?);
        let meta = self.metadata.as_ref().ok_or_else(super::corrupt)?;
        reader.refresh_with_history(&ledger, now, |id| {
            meta.seen.contains_key(&format!("{session}:{id}"))
        })
    }
    pub fn read_completion_ledger(&mut self, id: &str) -> Result<Value> {
        self.init()?;
        let meta = self.metadata.as_mut().ok_or_else(super::corrupt)?;
        if !meta.retired.contains(id) && !meta.hydrated.contains_key(id) {
            meta.hydrate(id, &self.ledgers, &mut self.rejected_ledgers)?;
        }
        Ok(meta.hydrated.get(id).map(|row| jsjson::clone_value(row)).unwrap_or_else(
            || json!({"completedTurns":0,"canonicalTurns":0,"turns":[],"instructionTargets":[]}),
        ))
    }
}

impl Metadata {
    fn hydrate(
        &mut self,
        id: &str,
        ledgers: &WorkerLedgerStore,
        rejected: &mut HashMap<String, &'static str>,
    ) -> Result<()> {
        let stored = match ledgers.read(id) {
            Ok(row) => row.unwrap_or_default(),
            Err(StoreError::Invalid(
                reason @ ("WORKER_LEDGER_INVALID" | "WORKER_LEDGER_CONFLICT"),
            )) => {
                ledgers.quarantine(id, reason)?;
                rejected.insert(id.into(), reason);
                Value::Null
            }
            Err(other) => return Err(other),
        };
        let stored = jsjson::Document(stored);
        let current = self
            .ledgers
            .swap_remove(id)
            .map(Ledger::value)
            .unwrap_or_default();
        let current = jsjson::Document(current);
        let event_targets = jsjson::Document(Value::Array(self.targets.read(id)));
        let events = event_targets.as_array().ok_or_else(super::corrupt)?;
        self.targets.remove(id);
        // Arbitrary missing session IDs must not accumulate as negative cache entries.
        if stored.is_null() && current.is_null() && events.is_empty() {
            return Ok(());
        }
        let mut result = jsjson::Document(merge_worker_ledgers(&stored, &current));
        let mut targets = InstructionTargetIndex::default();
        targets.restore(id, events);
        targets.restore(id, list(&stored, "instructionTargets"));
        targets.restore(id, events);
        result["instructionTargets"] = Value::Array(targets.read(id));
        ledgers.rebuild(id, &stored, &result)?;
        self.hydrated.insert(id.into(), result);
        Ok(())
    }
}

impl ThreadTranscriptStore {
    // Called under the canonical writer. Release the transcript cache before
    // evidence capture, which can invalidate catalog and transcript readers.
    pub(crate) fn reserve_cursor(&mut self) -> Result<u64> {
        let cursor = self.latest_cursor()? + 1;
        if cursor > jsjson::MAX_SAFE_INTEGER {
            return Err(StoreError::Invalid("Invalid transcript cursor"));
        }
        self.metadata.as_mut().expect("initialized").cursor = cursor;
        Ok(cursor)
    }

    pub(crate) fn append_lifecycle(&mut self, event: &Value) -> Result<()> {
        use super::files;
        use std::{fs, io::Write};
        const MAX: u64 = 16 * 1024 * 1024;
        let mut body = jsjson::stringify(event)?;
        body.push('\n');
        if body.len() as u64 > MAX {
            return Err(StoreError::Invalid(
                "Semantic transcript event exceeds 16777216 byte segment limit",
            ));
        }
        let path = self.paths.last().expect("active segment");
        if files::optional(path.metadata())?.is_some_and(|m| m.len() + body.len() as u64 > MAX) {
            files::optional(fs::remove_file(&self.paths[0]))?;
            for pair in self.paths.windows(2) {
                files::optional(fs::rename(&pair[1], &pair[0]))?;
            }
        }
        let mut file = files::open_private_append_file(path)?;
        file.write_all(body.as_bytes())?;
        files::close(file)
    }
}
