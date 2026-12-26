use super::super::{
    FullReplay, JournalSnapshot,
    lines::{Version, version},
};
use super::*;
use std::io::{Read, Write};

fn corrupt() -> StoreError {
    StoreError::Invalid("STRIGOI_CORRUPT_PINS")
}
fn missing() -> StoreError {
    StoreError::Invalid("STRIGOI_MISSING_PIN_INDEX")
}
pub(super) fn digest_string(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
fn strict(v: &Value, n: usize) -> bool {
    v.as_object().is_some_and(|o| o.len() == n)
}
pub(super) fn source(s: &Value) -> Result<Value> {
    let kind = string(s, "kind")?;
    let id = string(s, "id")?;
    let revision = string(s, "revision")?;
    let copy = &s["copy"];
    let ids = s["sessionIds"].as_array().ok_or_else(corrupt)?;
    let part = jsjson::js_number_to_index(&s["part"]).ok_or_else(corrupt)?;
    require(
        matches!(
            kind,
            "turn" | "instruction" | "worker-event" | "attention" | "workflow" | "artifact"
        ) && !id.is_empty()
            && !revision.is_empty()
            && digest_string(&s["sha256"])
            && digest_string(&s["coverageSourceId"])
            && strict(copy, 2)
            && valid_uuid(string(copy, "artifactId")?)
            && digest_string(&copy["sha256"])
            && ids.iter().all(|id| id.as_str().is_some_and(valid_uuid))
            && s.get("text").is_none(),
    )?;
    Ok(
        json!({"kind":kind,"id":id,"revision":revision,"sha256":s["sha256"],"coverageSourceId":s["coverageSourceId"],
        "copy":{"artifactId":copy["artifactId"],"sha256":copy["sha256"]},"sessionIds":ids,"part":part}),
    )
}
fn parse_sources(row: &Value) -> Result<Vec<Value>> {
    row["sources"]
        .as_array()
        .ok_or_else(corrupt)?
        .iter()
        .map(source)
        .collect()
}
type Key = (String, String, String);
#[derive(Default)]
struct Index {
    sources: Vec<Value>,
    keys: HashSet<Key>,
    pins: IndexSet<String>,
    hashes: Vec<String>,
}
impl Index {
    fn add(&mut self, rows: Vec<Value>) -> Result<()> {
        for row in rows {
            self.keys.insert((
                string(&row, "kind")?.into(),
                string(&row, "id")?.into(),
                string(&row, "revision")?.into(),
            ));
            self.pins.extend(
                list(&row, "sessionIds")
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned),
            );
            self.sources.push(row);
        }
        Ok(())
    }
}
fn baseline(file: Option<&std::fs::File>) -> Result<Option<Index>> {
    let Some(mut file) = file else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    (|| {
        let row = jsjson::document(&String::from_utf8_lossy(&bytes))?;
        let rows = parse_sources(&row)?;
        require(
            strict(&row, 3) && row["schemaVersion"] == 1 && row["sha256"] == hash(&json!(rows))?,
        )?;
        let mut index = Index::default();
        index.add(rows)?;
        Ok(Some(index))
    })()
    .map_err(|_: StoreError| corrupt())
}
struct Chain;
impl JournalFold for Chain {
    type State = Index;
    fn fold(&self, index: &mut Index, line: &str, _: usize) -> Result<()> {
        if line.is_empty() {
            return Ok(());
        }
        (|| {
            let row = jsjson::document(line)?;
            let previous = index.hashes.last().cloned().unwrap_or_else(empty);
            let sources = parse_sources(&row)?;
            require(
                strict(&row, 3)
                    && !sources.is_empty()
                    && row["previous"] == previous
                    && row["sha256"] == hash(&json!({"previous":previous,"sources":sources}))?,
            )?;
            index.add(sources)?;
            index.hashes.push(string(&row, "sha256")?.to_owned());
            Ok(())
        })()
        .map_err(|_: StoreError| corrupt())
    }
    fn tail(&self, _: &mut Index, _: &[u8]) -> Result<()> {
        Err(corrupt())
    }
}
fn empty() -> String {
    wire::digest("[]")
}
struct Head {
    count: usize,
    sha256: String,
    snapshot: JournalSnapshot,
    anchored: bool,
}
struct Loaded<T> {
    base: Option<T>,
    increment: T,
    head: Option<Head>,
}
pub(super) struct Archive {
    dir: PathBuf,
    base: ValidatedJournal<FullReplay<Option<Index>>>,
    journal: ValidatedJournal<Chain>,
    published_hash: Option<String>,
    confirmed: Option<(Version, Version)>,
}
impl Archive {
    pub(super) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            base: ValidatedJournal::new(dir.join("sources.json"), FullReplay(baseline)),
            journal: ValidatedJournal::new(dir.join("sources.jsonl"), Chain),
            published_hash: None,
            confirmed: None,
        }
    }
    fn load<T>(&mut self, select: impl Fn(&Index) -> T) -> Result<Loaded<T>> {
        let base = self.base.read_selected(|i| i.as_ref().map(&select))?;
        let optional = |name: &str| errors::optional(&self.dir.join(name));
        let marker = optional("sources.json.initialized")?;
        if base.is_some() != marker.is_some() {
            return Err(missing());
        }
        let head = optional("sources.jsonl.head")?;
        let body = optional("sources.jsonl.initialized")?;
        if !matches!(marker.as_deref(), None | Some(b"1\n" | b"2\n"))
            || !matches!(body.as_deref(), None | Some(b"1\n"))
        {
            return Err(corrupt());
        }
        let Some(head) = head else {
            if marker.as_deref() == Some(b"2\n")
                || body.is_some()
                || self.journal.path().try_exists()?
            {
                return Err(missing());
            }
            return Ok(Loaded {
                base,
                increment: select(&Index::default()),
                head: None,
            });
        };
        if body.is_none() {
            return Err(missing());
        }
        let (validated, snapshot) = self.journal.read_reconciled(|i| {
            let h = jsjson::document(&String::from_utf8_lossy(&head)).ok()?;
            let n = jsjson::js_number_to_index(&h["count"])? as usize;
            if !strict(&h, 2)
                || n > i.hashes.len()
                || h["sha256"]
                    != if n == 0 {
                        empty()
                    } else {
                        i.hashes[n - 1].clone()
                    }
            {
                return None;
            }
            Some((
                select(i),
                i.hashes.len(),
                i.hashes.last().cloned().unwrap_or_else(empty),
                n == i.hashes.len(),
            ))
        })?;
        if snapshot.version().is_none() {
            return Err(missing());
        }
        let (increment, count, sha256, anchored) = validated.ok_or_else(corrupt)?;
        if base.is_none() {
            return Err(missing());
        }
        Ok(Loaded {
            base,
            increment,
            head: Some(Head {
                count,
                sha256,
                snapshot,
                anchored,
            }),
        })
    }
    fn sync_base(&self) -> Result<()> {
        files::sync_private_file(self.base.path())?;
        files::sync_private_file(&self.dir.join("sources.json.initialized"))
    }
    fn write_head(&self, h: &Head) -> Result<()> {
        let bytes = wire::line(&json!({"count":h.count,"sha256":h.sha256}))?;
        files::write_atomic_private_body(
            &self.dir.join("sources.jsonl.head"),
            |f| Ok(f.write_all(&bytes)?),
            || self.journal.assert_current(&h.snapshot),
        )
    }
    fn confirm(&mut self, h: &Head) -> Result<()> {
        self.confirmed = None;
        files::sync_private_file(self.journal.path())?;
        self.write_head(h)?;
        self.confirmed = h
            .snapshot
            .version()
            .zip(version(&self.dir.join("sources.jsonl.head"))?);
        Ok(())
    }

    // Fresh captures often rediscover thousands of already-archived rows.
    // Only skip another fsync/rename for the very same confirmed files.
    // A restart, stale head, changed inode/ctime or uncertain sync forces
    // confirmation again, even if the last hash is unchanged.
    fn confirm_duplicate(&mut self, h: &Head) -> Result<()> {
        if h.anchored
            && self.published_hash.as_ref() == Some(&h.sha256)
            && let Some((journal, head)) = self.confirmed
            && h.snapshot.version() == Some(journal)
            && version(&self.dir.join("sources.jsonl.head"))? == Some(head)
        {
            return self.journal.assert_current(&h.snapshot);
        }
        self.confirm(h)
    }
    fn initialize(&mut self) -> Result<Head> {
        self.sync_base()?;
        files::write_atomic_private_body(
            self.journal.path(),
            |_| Ok(()),
            || {
                if self.journal.path().try_exists()? {
                    Err(StoreError::Changed(
                        "Journal appeared during initialization",
                    ))
                } else {
                    Ok(())
                }
            },
        )?;
        files::write_atomic_private_file(&self.dir.join("sources.jsonl.initialized"), "1\n")?;
        let (_, snapshot) = self.journal.read_snapshot(|_| ())?;
        if snapshot.version().is_none() || snapshot.committed_bytes() != 0 {
            return Err(StoreError::Changed("Journal changed during initialization"));
        }
        let head = Head {
            count: 0,
            sha256: empty(),
            snapshot,
            anchored: false,
        };
        self.confirm(&head)?;
        files::write_atomic_private_file(&self.dir.join("sources.json.initialized"), "2\n")?;
        Ok(head)
    }
    fn append(&mut self, h: Head, sources: Vec<Value>) -> Result<String> {
        let mut row = json!({"previous":h.sha256,"sources":sources});
        let digest = hash(&row)?;
        row["sha256"] = digest.clone().into();
        match self.journal.append(&row, Some(&h.snapshot)) {
            Err(e @ StoreError::Changed(_)) => {
                let Some(current) = self.load(|_| ())?.head else {
                    return Err(e);
                };
                if current.count != h.count || current.sha256 != h.sha256 {
                    return Err(e);
                }
                self.journal.append(&row, Some(&current.snapshot))?;
            }
            result => result?,
        }
        let current = self.load(|_| ())?.head.ok_or_else(corrupt)?;
        if current.count != h.count + 1 || current.sha256 != digest {
            return Err(corrupt());
        }
        self.write_head(&current)?;
        Ok(digest)
    }
}
impl StrigoiStore {
    pub fn sources(&self) -> Result<Vec<Value>> {
        self.with_authority(|| {
            let loaded = self.archive.lock().load(|i| i.sources.clone())?;
            let mut rows = loaded.base.unwrap_or_default();
            rows.extend(loaded.increment);
            Ok(rows)
        })
    }
    pub(super) fn has_source_pin(&self, ids: &[String]) -> Result<bool> {
        self.with_authority(|| {
            let safety = self.evidence_safety()?;
            let loaded = self
                .archive
                .lock()
                .load(|index| ids.iter().any(|id| index.pins.contains(id)))?;
            Ok(loaded.base == Some(true)
                || loaded.increment
                || list(&safety, "retainedSessionIds")
                    .iter()
                    .any(|id| ids.iter().any(|s| id == s)))
        })
    }

    pub fn source_pins(&self) -> Result<IndexSet<String>> {
        self.with_authority(|| {
            let mut ids: IndexSet<_> = list(&self.evidence_safety()?, "retainedSessionIds")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let loaded = self.archive.lock().load(|i| i.pins.clone())?;
            ids.extend(loaded.base.unwrap_or_default());
            ids.extend(loaded.increment);
            Ok(ids)
        })
    }
    // A valid suffix beyond a previous durable head can become durable on
    // confirmation alone. Invalidate once per confirmed digest, outside the
    // archive mutex, including after an ambiguous publication.
    fn publish_head(&self, mut archive: parking_lot::MutexGuard<'_, Archive>, digest: String) {
        if archive.published_hash.as_ref() != Some(&digest) {
            archive.published_hash = Some(digest);
            drop(archive);
            (self.pins_changed)();
        }
    }
    pub fn confirm_archive(&self) -> Result<()> {
        self.with_authority(|| {
            let mut archive = self.archive.lock();
            let loaded = archive.load(|_| ())?;
            if loaded.base.is_some() {
                archive.sync_base()?;
            }
            if let Some(head) = loaded.head {
                archive.confirm(&head)?;
                self.publish_head(archive, head.sha256);
            }
            Ok(())
        })
    }
    pub fn capture(&self, kind: &str, id: &str, value: &Value, ids: &[String]) -> Result<()> {
        let text = match value.as_str() {
            Some(s) => jsjson::node_utf8(s).to_string(),
            None => jsjson::stringify(value)?,
        };
        self.capture_text(kind, id, &text, ids)
    }
    pub(super) fn capture_text(
        &self,
        kind: &str,
        id: &str,
        text: &str,
        ids: &[String],
    ) -> Result<()> {
        let revision = wire::digest(text);
        let key = (kind.to_owned(), id.to_owned(), revision.clone());
        let exists = self.with_authority(|| -> Result<bool> {
            self.assert_retainable(ids)?;
            let mut archive = self.archive.lock();
            let loaded = archive.load(|i| i.keys.contains(&key))?;
            if loaded.base == Some(true) || loaded.increment {
                if loaded.base == Some(true) {
                    archive.sync_base()?;
                }
                if let Some(h) = loaded.head {
                    archive.confirm_duplicate(&h)?;
                    self.publish_head(archive, h.sha256);
                }
                return Ok(true);
            }
            Ok(false)
        })?;
        if exists {
            return Ok(());
        }
        let copies = self.copy_source(kind, id, &revision, text, ids)?;
        self.with_authority(|| {
            self.assert_retainable(ids)?;
            let mut archive = self.archive.lock();
            let loaded = archive.load(|i| i.keys.contains(&key))?;
            if loaded.base.is_none() {
                files::write_atomic_private_file(
                    archive.base.path(),
                    wire::line(&json!({"schemaVersion":1,"sources":[],"sha256":empty()}))?,
                )?;
                files::write_atomic_private_file(
                    &self.dir.join("sources.json.initialized"),
                    "1\n",
                )?;
            }
            let h = match loaded.head {
                Some(h) => h,
                None => archive.initialize()?,
            };
            let published = if loaded.base == Some(true) || loaded.increment {
                archive.confirm(&h)?;
                h.sha256
            } else {
                archive.append(h, copies)?
            };
            self.publish_head(archive, published);
            Ok(())
        })
    }
}
