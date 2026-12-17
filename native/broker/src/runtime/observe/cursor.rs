use super::{
    activity::digest,
    source::{CHUNK, scan},
    *,
};
use crate::{
    jsjson,
    store::{files, lines::Version},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

/// Serialize per owner. The checkpoint, never the cache, owns attribution.
pub struct NativeActivityCursor {
    directory: PathBuf,
    verified: indexmap::IndexMap<String, Verified>,
}

struct Verified {
    stamp: Version,
    offset: u64,
    hash: Sha256,
}

fn load(path: &Path) -> Result<Option<Value>> {
    let Some(file) = files::optional(File::open(path))? else {
        return Ok(None);
    };
    let mut body = String::new();
    file.take(1024 * 1024 + 1).read_to_string(&mut body)?;
    check(body.len() <= 1024 * 1024, "ACTIVITY_CURSOR_INVALID")?;
    let v = jsjson::document(&body)?;
    let hash = text(&v["digest"]);
    check(
        strict(
            &v,
            &[
                "schemaVersion",
                "offset",
                "digest",
                "sourceId",
                "device",
                "inode",
                "fromOffset",
                "attributionHash",
            ],
        ) && v["schemaVersion"] == 1
            && jsjson::js_number_to_index(&v["offset"]).is_some()
            && jsjson::js_number_to_index(&v["fromOffset"]).is_some()
            && hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            && v["sourceId"].is_string()
            && v["device"].is_number()
            && v["inode"].is_number()
            && v["attributionHash"].is_string(),
        "ACTIVITY_CURSOR_INVALID",
    )?;
    Ok(Some(v.0.clone()))
}

fn loss(c: &mut Collector<'_>, from: u64, through: u64, code: &'static str) -> Result<usize> {
    let mut row = json!({"schemaVersion":1,"eventId":c.clock.id(),
        "sourceKey":format!("source-loss:{}:{from}:{through}",c.source_id)});
    merge(&mut row, c.attribution);
    merge(
        &mut row,
        &json!({"observedAt":c.clock.now(),"kind":"capture.gap","operation":"capture","outcome":"unknown",
        "provenance":"provider-native","coverage":"partial","gap":"truncated-source"}),
    );
    c.recorder.append(row)?;
    Err(StoreError::Invalid(code))
}

fn hash_prefix(file: &File, end: u64) -> Result<Sha256> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; CHUNK];
    let mut at = 0;
    while at < end {
        let n = file.read_at(&mut buf[..(end - at).min(CHUNK as u64) as usize], at)?;
        check(n != 0, "ACTIVITY_SOURCE_TRUNCATED")?;
        hash.update(&buf[..n]);
        at += n as u64;
    }
    Ok(hash)
}

impl NativeActivityCursor {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            verified: Default::default(),
        }
    }

    // A best-effort running poll with no new complete lines must not
    // reconstruct all durable pairings or append another turn marker.
    pub(super) fn unchanged(
        &self,
        interval: &Value,
        source_id: &str,
        attr: &Value,
    ) -> Result<bool> {
        let key = digest(source_id);
        let Some(known) = self.verified.get(&key) else {
            return Ok(false);
        };
        if known.offset != index(&interval["throughOffset"]) {
            return Ok(false);
        }
        let Some(cursor) = load(&self.directory.join(format!("{key}.json")))? else {
            return Ok(false);
        };
        let root = jsjson::node_utf8(text(&interval["sourceRoot"]));
        let path = jsjson::node_utf8(text(&interval["path"]));
        let file = open_contained_source(Path::new(root.as_ref()), Path::new(path.as_ref()))?;
        Ok(Version::from(file.metadata()?) == known.stamp
            && cursor["sourceId"] == source_id
            && cursor["fromOffset"] == interval["fromOffset"]
            && cursor["offset"] == known.offset
            && cursor["attributionHash"] == digest(&attribution_key(attr)?)
            && cursor["digest"] == hex::encode(known.hash.clone().finalize())
            && cursor["inode"].as_f64() == Some(known.stamp.ino as f64)
            && cursor["device"].as_f64() == Some(known.stamp.dev as f64))
    }

    pub fn collect(
        &mut self,
        interval: &Value,
        c: &mut Collector<'_>,
        mut parse: impl FnMut(&Value) -> Vec<Value>,
    ) -> Result<usize> {
        let from = jsjson::js_number_to_index(&interval["fromOffset"])
            .ok_or(StoreError::Invalid("ACTIVITY_INTERVAL_INVALID"))?;
        let through = jsjson::js_number_to_index(&interval["throughOffset"])
            .ok_or(StoreError::Invalid("ACTIVITY_INTERVAL_INVALID"))?;
        check(through >= from, "ACTIVITY_INTERVAL_INVALID")?;
        files::ensure_private_directory(&self.directory)?;
        let key = digest(c.source_id);
        let path = self.directory.join(format!("{key}.json"));
        let cursor = load(&path)?;
        let attr = digest(&attribution_key(c.attribution)?);
        if let Some(old) = &cursor {
            check(
                index(&old["fromOffset"]) == from && old["attributionHash"] == attr,
                "ACTIVITY_ATTRIBUTION_CONFLICT",
            )?;
        }
        let root = jsjson::node_utf8(text(&interval["sourceRoot"]));
        let source = jsjson::node_utf8(text(&interval["path"]));
        let file = open_contained_source(Path::new(root.as_ref()), Path::new(source.as_ref()))?;
        let meta = file.metadata()?;
        check(meta.is_file(), "ACTIVITY_SOURCE_NOT_FILE")?;
        let stamp = Version::from(meta);
        let initial = cursor.as_ref().map_or(from, |v| index(&v["offset"]));
        if let Some(old) = &cursor
            && (old["sourceId"] != c.source_id
                || old["inode"].as_f64() != Some(stamp.ino as f64)
                || old["device"].as_f64() != Some(stamp.dev as f64)
                || stamp.size < initial)
        {
            return loss(c, from, through, "ACTIVITY_SOURCE_REPLACED");
        }
        check(
            from <= initial && through <= stamp.size,
            "ACTIVITY_INTERVAL_GAP",
        )?;
        check(initial <= through, "ACTIVITY_INTERVAL_STALE")?;

        // Idle polls use the verified hash state. On mutation (even growth)
        // authenticate the acknowledged prefix before accepting new events.
        // A worker may have changed an arbitrary interior byte and appended.
        let mut hash = match self.verified.get(&key) {
            Some(v) if v.stamp == stamp && v.offset == initial => v.hash.clone(),
            _ => hash_prefix(&file, initial)?,
        };
        if let Some(old) = &cursor
            && old["digest"] != hex::encode(hash.clone().finalize())
        {
            return loss(c, from, through, "ACTIVITY_SOURCE_MODIFIED");
        }
        let mut count = 0;
        let offset = scan(&file, initial, through, |at, raw| {
            let line = String::from_utf8_lossy(&raw[..raw.len() - 1]);
            count += c.collect_native_activity(at, &line, &mut parse)?;
            hash.update(raw);
            Ok(true)
        })?;
        // Never advance a byte until all corresponding appends have succeeded.
        if cursor.is_none() || offset != initial {
            let value = json!({"schemaVersion":1,"sourceId":c.source_id,"device":jsjson::number(stamp.dev as f64),
                "inode":jsjson::number(stamp.ino as f64),"fromOffset":from,"attributionHash":attr,
                "offset":offset,"digest":hex::encode(hash.clone().finalize())});
            files::write_atomic_private_file(&path, jsjson::stringify(&value)?)?;
        }
        if self.verified.len() >= 256 && !self.verified.contains_key(&key) {
            self.verified.shift_remove_index(0);
        }
        self.verified.insert(
            key,
            Verified {
                stamp,
                offset,
                hash,
            },
        );
        Ok(count)
    }
}
