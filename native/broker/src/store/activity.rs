use super::activity_index::ActivityDiskIndex;
use super::{
    Result, StoreError, files,
    lines::{Version, version},
    list, number, string, wire,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const FRAME: usize = 256 * 1024;
const CHANGED: &str = "ACTIVITY_JOURNAL_CHANGED";
const MANIFEST: &str = "ACTIVITY_MANIFEST_CONFLICT";
const SEGMENT: &str = "ACTIVITY_SEGMENT_CONFLICT";
const RETIRED: &str = "ACTIVITY_RETIREMENT_CONFLICT";
const TRUNCATED: &str = "ACTIVITY_JOURNAL_TRUNCATED";

fn check(ok: bool, code: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(StoreError::Invalid(code))
    }
}
fn path(dir: &Path, id: u64) -> PathBuf {
    if id == 0 {
        dir.join("activity.jsonl")
    } else {
        dir.join(format!("activity-segment-{id}.jsonl"))
    }
}
fn read_json(file: &Path) -> Result<Option<crate::jsjson::Document>> {
    files::optional(File::open(file))?
        .map(|f| Ok(crate::jsjson::document_reader(f)?))
        .transpose()
}
fn checksum(hash: &Sha256) -> String {
    hex::encode(hash.clone().finalize())
}
fn verify(file: &File, len: u64, hash: &str, code: &'static str) -> Result<()> {
    let mut digest = Sha256::new();
    let mut pos = 0;
    let mut buf = vec![0; 65536];
    while pos < len {
        let n = (len - pos).min(buf.len() as u64) as usize;
        let got = file.read_at(&mut buf[..n], pos)?;
        check(got > 0, code)?;
        digest.update(&buf[..got]);
        pos += got as u64;
    }
    check(checksum(&digest) == hash, code)
}

#[derive(Default)]
struct Chain {
    saved: Option<crate::jsjson::Document>,
    hash: Sha256,
    count: u64,
    prefix: Option<String>,
}
impl Chain {
    fn update(&mut self, proof: Option<&[u8]>) {
        if let Some(p) = proof {
            self.hash.update(p);
            self.count += 1;
        }
        if let Some(saved) = &self.saved
            && saved["count"] == self.count
            && saved["hash"] == checksum(&self.hash)
        {
            self.prefix = saved["prefix"].as_str().map(str::to_owned);
        }
    }
}

pub struct AgentActivityStore {
    directory: PathBuf,
    index: ActivityDiskIndex,
    manifest: Value,
    stamps: HashMap<PathBuf, Option<Version>>,
    chain: Chain,
    pinned: usize,
    cap: u64,
    pub sequence: u64,
    last: u64,
    active_bytes: u64,
    active_hash: String,
    dropped: u64,
    staged: Vec<Value>,
    generation: u64,
    uncertain: bool,
}

impl AgentActivityStore {
    /// Pass the activity directory itself, as in AgentActivityStore.open.
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_with_cap(dir, 2 * 1024 * 1024 * 1024)
    }
    pub fn open_with_cap(dir: &Path, cap: u64) -> Result<Self> {
        check(
            (1024..=9_007_199_254_740_991).contains(&cap),
            "ACTIVITY_RETENTION_INVALID",
        )?;
        let pins = read_json(&dir.join("activity-pins.json"))?
            .unwrap_or_else(|| crate::jsjson::Document(json!([])));
        let pins = pins.as_array().ok_or_else(super::corrupt)?;
        super::require(
            pins.len() <= 1024 && pins.iter().all(|id| id.as_str().is_some_and(wire::uuid)),
        )?;
        let health = dir.join("activity-health.json");
        let before = version(&health)?;
        let raw = read_json(&health)?;
        let v2 = raw.as_ref().is_some_and(|r| r["version"] == 2);
        let manifest = if v2 {
            wire::parse("manifest", &*raw.ok_or_else(super::corrupt)?)?
        } else {
            for entry in files::optional(fs::read_dir(dir))?.into_iter().flatten() {
                let name = entry?.file_name();
                let name = name.to_string_lossy();
                check(
                    !matches!(
                        name.as_ref(),
                        "activity-retired.bin" | "activity-projection.json"
                    ) && segment_number(&name).is_none(),
                    "ACTIVITY_MANIFEST_MISSING",
                )?;
            }
            let old = wire::parse(
                "legacyHealth",
                &raw.unwrap_or_else(|| crate::jsjson::Document(json!({"sequence":0,"dropped":0}))),
            )?;
            let size = version(&path(dir, 0))?.map_or(0, |v| v.size);
            json!({"active":0,"sequence":old["sequence"],"dropped":old["dropped"],"through":if size==0{number(&old,"sequence")}else{0},
                "sealed":[],"retiredBytes":0,"retiredHash":wire::digest([]),"migrating":size>target(cap)})
        };
        let through = number(&manifest, "through");
        check(
            through <= number(&manifest, "sequence")
                && list(&manifest, "sealed")
                    .iter()
                    .all(|s| number(s, "last") > through)
                && (manifest["migrating"] != true
                    || manifest["active"] == 0
                        && list(&manifest, "sealed").is_empty()
                        && through == 0)
                && number(&manifest, "retiredBytes").is_multiple_of(64),
            MANIFEST,
        )?;
        let saved = read_json(&dir.join("activity-projection.json")).unwrap_or_default();
        let mut store = Self {
            directory: dir.into(),
            index: ActivityDiskIndex::new()?,
            stamps: HashMap::from([(health, before)]),
            chain: Chain {
                saved,
                ..Default::default()
            },
            cap,
            pinned: pins
                .iter()
                .filter_map(Value::as_str)
                .collect::<HashSet<_>>()
                .len(),
            sequence: through,
            last: 0,
            active_bytes: 0,
            active_hash: String::new(),
            dropped: number(&manifest, "dropped"),
            staged: Vec::new(),
            manifest,
            generation: 1,
            uncertain: false,
        };
        store.chain.update(None);
        store.restore_retired()?;
        for seal in list(&store.manifest, "sealed").to_vec() {
            let (len, hash) = store.scan(number(&seal, "id"), false)?;
            check(
                seal["bytes"] == len && seal["hash"] == hash && seal["last"] == store.last,
                SEGMENT,
            )?;
        }
        let active = number(&store.manifest, "active");
        if v2 || version(&path(dir, active))?.is_some() {
            (store.active_bytes, store.active_hash) = store.scan(active, true)?;
        } else {
            store.stamps.insert(path(dir, active), None);
        }
        store.check_layout()?;
        store.verify_stamps()?;
        store.index.commit()?;
        Ok(store)
    }

    fn restore_retired(&mut self) -> Result<()> {
        let name = self.directory.join("activity-retired.bin");
        let len = number(&self.manifest, "retiredBytes");
        let Some(file) = files::optional(File::open(&name))? else {
            return check(len == 0, "ACTIVITY_RETIREMENT_MISSING");
        };
        let stamp = Version::from(file.metadata()?);
        check(stamp.size >= len, "ACTIVITY_RETIREMENT_TRUNCATED")?;
        let mut reader = BufReader::with_capacity(65536, file);
        let mut hash = Sha256::new();
        let mut record = [0; 64];
        for _ in 0..len / 64 {
            reader.read_exact(&mut record)?;
            hash.update(record);
            self.index.remember(&record)?;
            if record[32..].iter().any(|b| *b != 0) {
                self.chain.update(Some(&record));
            }
        }
        check(
            self.manifest["retiredHash"] == checksum(&hash) && version(&name)? == Some(stamp),
            RETIRED,
        )?;
        self.stamps.insert(name, Some(stamp));
        Ok(())
    }

    fn scan(&mut self, id: u64, active: bool) -> Result<(u64, String)> {
        let name = path(&self.directory, id);
        let file = File::open(&name)?;
        let stamp = Version::from(file.metadata()?);
        let mut reader = BufReader::with_capacity(65536, file.take(stamp.size));
        let mut hash = Sha256::new();
        let mut offset = 0;
        let mut last = 0;
        let mut line = Vec::new();
        let migrating = self.manifest["migrating"] == true;
        let target = crate::jsjson::js_number_to_index(&self.manifest["migrationTarget"])
            .unwrap_or_else(|| target(self.cap));
        let mut stage = Stage::default();
        while offset < stamp.size {
            line.clear();
            let len = reader
                .by_ref()
                .take(FRAME as u64 + 1)
                .read_until(b'\n', &mut line)?;
            check(len != 0, TRUNCATED)?;
            check(len <= FRAME, "ACTIVITY_FRAME_LIMIT")?;
            if !line.ends_with(b"\n") {
                break;
            }
            if len > 1 {
                check(std::str::from_utf8(&line).is_ok(), "ACTIVITY_INVALID_UTF8")?;
                let row = wire::parse(
                    "activity",
                    &*crate::jsjson::document(&String::from_utf8_lossy(&line))?,
                )?;
                let seq = number(&row, "sequence");
                check(last != 0 || id == 0 || seq == id, SEGMENT)?;
                check(seq > self.last, "ACTIVITY_JOURNAL_CONFLICT")?;
                if migrating {
                    if stage.len > 0 && stage.len + len as u64 > target {
                        self.staged.push(stage.finish());
                    }
                    stage.add(seq, &line);
                }
                last = seq;
                self.last = seq;
                if seq > number(&self.manifest, "through") {
                    if let Some(proof) = self.index.add(&row, id, offset, &line)? {
                        self.chain.update(Some(&proof));
                    }
                    self.sequence = seq;
                }
            }
            hash.update(&line);
            offset += len as u64;
        }
        if stage.len > 0 {
            self.staged.push(stage.finish());
        }
        check(version(&name)? == Some(stamp), CHANGED)?;
        if active {
            check(
                self.sequence >= number(&self.manifest, "sequence"),
                TRUNCATED,
            )?;
            check(
                if last == 0 {
                    id == 0 || id == self.sequence + 1
                } else {
                    last > number(&self.manifest, "through")
                },
                MANIFEST,
            )?;
        }
        if offset < stamp.size {
            check(active, SEGMENT)?;
            let marker = format!("{id}-{offset}-{}", wire::digest(&line));
            let evidence = self
                .directory
                .join(format!("activity-torn-tail-{marker}.bin"));
            let marked = self.manifest["torn"] == marker;
            if !marked {
                self.dropped += 1;
            }
            if marked || evidence.try_exists()? {
                let file = File::open(evidence)?;
                let code = "ACTIVITY_TORN_EVIDENCE_CONFLICT";
                check(file.metadata()?.len() == line.len() as u64, code)?;
                verify(&file, line.len() as u64, &wire::digest(&line), code)?;
            }
        }
        self.stamps.insert(name, Some(stamp));
        Ok((offset, checksum(&hash)))
    }

    fn check_layout(&self) -> Result<()> {
        let mut live: HashSet<_> = list(&self.manifest, "sealed")
            .iter()
            .map(|s| number(s, "id"))
            .collect();
        let active = number(&self.manifest, "active");
        live.insert(active);
        let mut pending = HashMap::new();
        for proof in list(&self.manifest, "reclaim") {
            let id = number(proof, "id");
            check(
                !live.contains(&id) && number(proof, "last") <= number(&self.manifest, "through"),
                MANIFEST,
            )?;
            pending.insert(id, proof);
        }
        if let Some(source) = self.manifest.get("migrated") {
            check(
                source["id"] == 0
                    && !live.contains(&0)
                    && source["last"] == self.manifest["sequence"],
                MANIFEST,
            )?;
            let mut chunks = list(&self.manifest, "sealed").to_vec();
            chunks.push(json!({"id":active,"last":self.sequence,"bytes":self.active_bytes,"hash":self.active_hash}));
            check(
                source["copyHash"] == wire::digest(wire::stringify(&Value::Array(chunks))?),
                SEGMENT,
            )?;
            pending.insert(0, source);
        }
        // Interrupted v1 migration: validate any staged copy against its
        // exact source bytes. Reads still use the authoritative v1 file.
        for segment in &self.staged {
            pending.insert(number(segment, "id"), segment);
        }
        for entry in files::optional(fs::read_dir(&self.directory))?
            .into_iter()
            .flatten()
        {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let id = if name == "activity.jsonl" {
                0
            } else if let Some(id) = segment_number(&name) {
                if id == 0 || name.starts_with("activity-segment-0") {
                    continue;
                }
                id
            } else {
                continue;
            };
            if live.contains(&id) {
                continue;
            }
            let file = File::open(entry.path())?;
            let len = file.metadata()?.len();
            let code = "ACTIVITY_UNEXPECTED_SEGMENT";
            if let Some(proof) = pending.get(&id) {
                let code = if self.manifest["migrating"] == true {
                    SEGMENT
                } else {
                    code
                };
                check(proof["bytes"] == len, code)?;
                verify(&file, len, string(proof, "hash")?, code)?;
            } else {
                check(len == 0, code)?;
            }
        }
        Ok(())
    }
    fn verify_stamps(&self) -> Result<()> {
        for (file, stamp) in &self.stamps {
            check(
                version(file)? == *stamp,
                match file.file_name().and_then(|n| n.to_str()) {
                    Some("activity-health.json") => "ACTIVITY_MANIFEST_CHANGED",
                    Some("activity-retired.bin") => RETIRED,
                    _ => CHANGED,
                },
            )?;
        }
        Ok(())
    }
}

fn target(cap: u64) -> u64 {
    (cap / 64).clamp(1, 1 << 20)
}
fn segment_number(name: &str) -> Option<u64> {
    let s = name
        .strip_prefix("activity-segment-")?
        .strip_suffix(".jsonl")?;
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(s.parse().unwrap_or(u64::MAX))
}
#[derive(Default)]
struct Stage {
    id: u64,
    last: u64,
    len: u64,
    hash: Sha256,
}
impl Stage {
    fn add(&mut self, sequence: u64, line: &[u8]) {
        if self.len == 0 {
            self.id = sequence;
        }
        self.last = sequence;
        self.len += line.len() as u64;
        self.hash.update(line);
    }
    fn finish(&mut self) -> Value {
        let stage = std::mem::take(self);
        json!({"id":stage.id,"last":stage.last,"bytes":stage.len,"hash":checksum(&stage.hash)})
    }
}
mod read;
