use super::activity_index::ActivityDiskIndex;
use super::{
    Result, StoreError, files,
    lines::{Version, version},
    list, number, string, wire,
};
use indexmap::IndexSet;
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

pub(super) fn valid_uuid(run: &str) -> bool {
    wire::uuid(run)
        && !(run.contains('F') && run.eq_ignore_ascii_case("ffffffff-ffff-ffff-ffff-ffffffffffff"))
}

// wire::parse handles the generated schema. Its shared UUID validator
// accepts a mixed-case max UUID, while z.uuid() only admits lowercase.
// Check only UUID fields, never opaque strings such as a report ID.
pub(super) fn parse_event(raw: &Value) -> Result<Value> {
    let event = wire::parse("activity", raw)?;
    let coordination = &event["coordination"];
    let succession = &event["succession"];
    let ids = [
        &event["eventId"],
        &event["runId"],
        &event["workerId"],
        &event["sessionId"],
        &event["instructionId"],
        &event["executionId"],
        &event["causationId"],
        &event["parentEventId"],
        &coordination["auditId"],
        &coordination["handoffId"],
        &succession["transitionId"],
    ];
    super::require(
        ids.into_iter()
            .chain(list(succession, "turns").iter().map(|turn| &turn["id"]))
            .filter_map(Value::as_str)
            .all(valid_uuid),
    )?;
    Ok(event)
}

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
    pins: IndexSet<String>,
    writable: bool,
    cap: u64,
    pub sequence: u64,
    last: u64,
    // Rebuilt alongside the index. Capacity probes never publish counters.
    retained: u64,
    index_bytes: u64,
    sealed_bytes: u64,
    active_bytes: u64,
    active_hash: Sha256,
    retired_hash: Sha256,
    dropped: u64,
    staged: Vec<Value>,
    instance: uuid::Uuid,
    generation: u64,
    uncertain: bool,
}

impl AgentActivityStore {
    /// Pass the activity directory itself, as in AgentActivityStore.open.
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_with_cap(dir, 2 * 1024 * 1024 * 1024)
    }
    pub fn open_with_cap(dir: &Path, cap: u64) -> Result<Self> {
        Self::load(dir, cap, false)
    }
    /// Single writable recorder, opened only after acquiring broker.lock.sqlite.
    pub fn open_writable(dir: &Path) -> Result<Self> {
        Self::load(dir, 2 * 1024 * 1024 * 1024, true)
    }
    fn load(dir: &Path, cap: u64, writable: bool) -> Result<Self> {
        check(
            (1024..=9_007_199_254_740_991).contains(&cap),
            "ACTIVITY_RETENTION_INVALID",
        )?;
        if writable {
            files::ensure_private_directory(dir)?;
        }
        let index = ActivityDiskIndex::new(writable.then_some(dir))?;
        let pins = read_json(&dir.join("activity-pins.json"))?
            .unwrap_or_else(|| crate::jsjson::Document(json!([])));
        let pins = pins.as_array().ok_or_else(super::corrupt)?;
        super::require(
            pins.len() <= 1024 && pins.iter().all(|id| id.as_str().is_some_and(valid_uuid)),
        )?;
        let health = dir.join("activity-health.json");
        let mut before = version(&health)?;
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
            let size = if writable {
                let f = files::open_private_append_file(&path(dir, 0))?;
                f.sync_all()?;
                let size = f.metadata()?.len();
                files::close(f)?;
                size
            } else {
                version(&path(dir, 0))?.map_or(0, |v| v.size)
            };
            let mut initial = json!({"sequence":old["sequence"],"dropped":old["dropped"],"version":2,
                "active":0,"sealed":[],"through":if size==0{number(&old,"sequence")}else{0},
                "retiredBytes":0,"retiredHash":wire::digest([]),"migrating":size>target(cap)});
            if size > target(cap) {
                initial["migrationTarget"] = target(cap).into();
            }
            if writable {
                before = repair::publish_health(&health, before, &initial)?;
            }
            initial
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
            index,
            writable,
            stamps: HashMap::from([(health, before)]),
            chain: Chain {
                saved,
                ..Default::default()
            },
            cap,
            pins: pins
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            sequence: through,
            last: 0,
            retained: 0,
            index_bytes: 0,
            sealed_bytes: 0,
            active_bytes: 0,
            active_hash: Sha256::new(),
            retired_hash: Sha256::new(),
            dropped: number(&manifest, "dropped"),
            staged: Vec::new(),
            manifest,
            instance: uuid::Uuid::new_v4(),
            generation: 1,
            uncertain: false,
        };
        store.chain.update(None);
        store.restore_retired()?;
        for seal in list(&store.manifest, "sealed").to_vec() {
            let (len, hash) = store.scan(number(&seal, "id"), false)?;
            check(
                seal["bytes"] == len
                    && seal["hash"] == checksum(&hash)
                    && seal["last"] == store.last,
                SEGMENT,
            )?;
        }
        let active = number(&store.manifest, "active");
        if v2 || version(&path(dir, active))?.is_some() {
            (store.active_bytes, store.active_hash) = store.scan(active, true)?;
        } else {
            store.stamps.insert(path(dir, active), None);
        }
        if writable {
            if store.manifest["torn"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            {
                let mut next = store.manifest.clone();
                repair::remove(&mut next, "torn");
                store.save(next)?;
            }
            store.check_manifest()?;
            files::sync_private_file(&path(dir, number(&store.manifest, "active")))?;
        }
        // The saved watermark can only authenticate a prefix present on open.
        // Never allow a later append to make an unverified hint authoritative.
        store.chain.saved = None;
        store.check_layout(false)?;
        store.verify_stamps()?;
        store.index.commit_rebuild()?;
        store.index_bytes = store.index.bytes()?;
        store.refresh_sealed_bytes();
        Ok(store)
    }

    fn restore_retired(&mut self) -> Result<()> {
        let name = self.directory.join("activity-retired.bin");
        let len = number(&self.manifest, "retiredBytes");
        let Some(file) = files::optional(
            fs::OpenOptions::new()
                .read(true)
                .write(self.writable)
                .open(&name),
        )?
        else {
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
        self.retired_hash = hash;
        if self.writable && stamp.size > len {
            self.check_manifest()?;
            reader.get_ref().set_len(len)?;
            reader.get_ref().sync_all()?;
        }
        self.stamps.insert(name.clone(), version(&name)?);
        Ok(())
    }

    fn check_layout(&mut self, published: bool) -> Result<()> {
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
            chunks.push(json!({"id":active,"last":self.sequence,"bytes":self.active_bytes,"hash":checksum(&self.active_hash)}));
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
        let mut verified = Vec::new();
        // During publication, only the explicitly retired files are eligible.
        // Recovery additionally checks for abandoned rotation output.
        let names = if published {
            pending
                .keys()
                .map(|id| path(&self.directory, *id))
                .collect::<Vec<_>>()
        } else {
            files::optional(fs::read_dir(&self.directory))?
                .into_iter()
                .flatten()
                .map(|entry| entry.map(|e| e.path()))
                .collect::<std::io::Result<Vec<_>>>()?
        };
        for file_path in names {
            let name = file_path.file_name().unwrap_or_default().to_string_lossy();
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
            let file = File::open(&file_path)?;
            let stamp = Version::from(file.metadata()?);
            let len = stamp.size;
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
            check(version(&file_path)? == Some(stamp), code)?;
            verified.push((file_path, stamp));
        }
        if self.writable {
            let clear = !pending.is_empty();
            if self.manifest.get("migrated").is_some() {
                self.verify_projection()?;
            } else {
                self.check_manifest()?;
            }
            for (file, stamp) in verified {
                check(version(&file)? == Some(stamp), CHANGED)?;
                fs::remove_file(&file)?;
                self.stamps.remove(&file);
            }
            files::sync_and_close(File::open(&self.directory)?)?;
            if clear {
                let mut next = self.manifest.clone();
                for name in ["reclaim", "migrated", "migrationTarget"] {
                    repair::remove(&mut next, name);
                }
                self.save(next)?;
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
    body: Vec<u8>,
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
mod pins;
mod projection;
mod recorder;
pub(crate) use recorder::ActivityRecorder;
mod read;
mod repair;
mod write;
