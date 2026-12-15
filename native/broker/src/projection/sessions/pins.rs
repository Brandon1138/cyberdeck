//! Startup retention is conditional on the integrity of Strigoi's evidence.
//! Read only files inside the copy. A damaged reference inhibits retirement.
use super::{Result, StoreError, rows, text, valid_uuid};
use crate::store::{complete_jsonl_lines, stringify};
use indexmap::IndexSet;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

const BAD: StoreError = StoreError::Invalid("STRIGOI_CORRUPT_PINS");
fn check(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(BAD) }
}

fn hash(value: &Value) -> Result<String> {
    Ok(hex::encode(Sha256::digest(stringify(value)?)))
}

fn optional(root: &Path, name: &str) -> Result<Option<String>> {
    let path = root.join(name);
    match fs::symlink_metadata(&path) {
        Ok(info) if info.is_file() => Ok(Some(fs::read_to_string(path)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(BAD),
    }
}

fn dir(root: &Path, name: &str) -> Result<()> {
    match fs::symlink_metadata(root.join(name)) {
        Ok(info) => check(info.is_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(BAD),
    }
}

fn artifact(root: &Path, reference: &Value, limit: u64) -> Result<String> {
    let id = text(&reference["artifactId"]);
    let digest = text(&reference["sha256"]);
    check(valid_uuid(id) && digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_hexdigit()))?;
    let root = root.join("artifacts");
    dir(&root, "metadata")?;
    dir(&root, "sha256")?;
    let meta = optional(&root.join("metadata"), &format!("{id}.json"))?.ok_or(BAD)?;
    let raw: Value = serde_json::from_str(&meta)?;
    let descriptor = &raw["descriptor"];
    let file = root.join("sha256").join(digest);
    let info = fs::symlink_metadata(&file)?;
    check(
        info.is_file()
            && info.len() <= limit
            && descriptor["byteLength"] == info.len()
            && descriptor["id"] == id
            && descriptor["content"]["kind"] == "file"
            && descriptor["digest"] == format!("sha256:{digest}")
            && Path::new(text(&descriptor["content"]["path"]))
                .ends_with(Path::new("artifacts/sha256").join(digest)),
    )?;
    let body = fs::read_to_string(file)?;
    check(hex::encode(Sha256::digest(&body)) == digest)?;
    Ok(body)
}

fn add_ids(pins: &mut IndexSet<String>, ids: &Value) -> Result<()> {
    for id in ids.as_array().ok_or(BAD)? {
        check(valid_uuid(text(id)))?;
        pins.insert(text(id).into());
    }
    Ok(())
}

fn source(root: &Path, pins: &mut IndexSet<String>, row: &Value) -> Result<String> {
    add_ids(pins, &row["sessionIds"])?;
    let key = json!([
        row["kind"],
        row["id"],
        row["revision"],
        row["sha256"],
        row["part"]
    ]);
    check(row["coverageSourceId"] == hash(&key)? && row.get("text").is_none())?;
    artifact(root, &row["copy"], 32768)
}

// Walk both the linked legacy inventory and the v2 tree in page order.
fn packet(root: &Path, pins: &mut IndexSet<String>, reference: &Value) -> Result<()> {
    let manifest: Value = serde_json::from_str(&artifact(root, reference, 256 * 1024)?)?;
    let v2 = manifest["schemaVersion"] == 2;
    check(
        (v2 || manifest["schemaVersion"] == 1) && manifest["coverageId"] == reference["coverageId"],
    )?;
    let count = manifest["sourceCount"].as_u64().ok_or(BAD)?;
    if count == 0 {
        return check(manifest["inventory"].is_null());
    }
    let mut work = vec![(
        manifest["inventory"].clone(),
        if v2 {
            manifest["inventoryPages"].as_u64().ok_or(BAD)?
        } else {
            0
        },
    )];
    let mut seen = HashSet::new();
    let mut offset = 0;
    while let Some((next, n)) = work.pop() {
        check(seen.insert(text(&next["artifactId"]).to_owned()))?;
        let item: Value = serde_json::from_str(&artifact(root, &next, 256 * 1024)?)?;
        let page = if !v2 {
            if let Some(next) = item.get("next") {
                work.push((next.clone(), 0))
            }
            item
        } else if n == 1 {
            check(item["offset"] == offset)?;
            let page: Value = serde_json::from_str(&artifact(root, &item["page"], 256 * 1024)?)?;
            check(page.get("next").is_none())?;
            page
        } else {
            let mut size = 0u64;
            for child in [&item["right"], &item["left"]] {
                let length = child["count"].as_u64().filter(|v| *v > 0).ok_or(BAD)?;
                size = size.checked_add(length).ok_or(BAD)?;
                work.push((child["ref"].clone(), length));
            }
            check(size == n)?;
            continue;
        };
        let entries = page["sources"].as_array().ok_or(BAD)?;
        check((1..=64).contains(&entries.len()))?;
        let mut bytes = 0;
        for row in entries {
            bytes += source(root, pins, row)?.len();
            offset += 1;
        }
        check(bytes <= 32768 && offset <= count)?;
    }
    check(offset == count)
}

fn safety(root: &Path, pins: &mut IndexSet<String>) -> Result<()> {
    let Some(body) = optional(root, "evidence-safety.json")? else {
        return check(optional(root, "evidence-safety.json.initialized")?.is_none());
    };
    let envelope: Value = serde_json::from_str(&body)?;
    let state = &envelope["state"];
    check(state["schemaVersion"] == 1 && envelope["sha256"] == hash(state)?)?;
    add_ids(pins, &state["retainedSessionIds"])?;
    let mut deleted = HashSet::new();
    for row in state["deletions"].as_array().ok_or(BAD)? {
        let id = text(&row["sessionId"]);
        check(
            valid_uuid(id)
                && deleted.insert(id)
                && matches!(text(&row["phase"]), "pending" | "complete")
                && !rows(&state["retainedSessionIds"]).iter().any(|r| r == id),
        )?;
        pins.insert(id.into());
    }
    Ok(())
}

fn archive(root: &Path, mut add: impl FnMut(&Value) -> Result<()>) -> Result<()> {
    let marker = optional(root, "sources.json.initialized")?;
    let base = optional(root, "sources.json")?;
    if let Some(body) = &base {
        check(matches!(marker.as_deref(), Some("1\n" | "2\n")))?;
        let record: Value = serde_json::from_str(body)?;
        check(record["schemaVersion"] == 1 && record["sha256"] == hash(&record["sources"])?)?;
        for entry in record["sources"].as_array().ok_or(BAD)? {
            add(entry)?
        }
    } else {
        check(marker.is_none())?
    }
    let path = root.join("sources.jsonl");
    let ready = optional(root, "sources.jsonl.initialized")?;
    let Some(body) = optional(root, "sources.jsonl.head")? else {
        return check(marker.as_deref() != Some("2\n") && ready.is_none() && !path.try_exists()?);
    };
    check(
        base.is_some() && ready.as_deref() == Some("1\n") && fs::symlink_metadata(&path)?.is_file(),
    )?;
    let head: Value = serde_json::from_str(&body)?;
    let mut previous = hash(&json!([]))?;
    let mut n = 0u64;
    let mut confirmed = head["count"] == 0 && head["sha256"] == previous;
    let boundary = complete_jsonl_lines(&path, |line, _| {
        if line.is_empty() {
            return Ok(());
        }
        let row: Value = serde_json::from_str(line)?;
        let entries = row["sources"].as_array().ok_or(BAD)?;
        check(!entries.is_empty() && row["previous"] == previous)?;
        previous = hash(&json!({"previous":previous,"sources":entries}))?;
        check(row["sha256"] == previous)?;
        for entry in entries {
            add(entry)?
        }
        n += 1;
        if head["count"] == n {
            confirmed = head["sha256"] == previous
        }
        Ok(())
    })?;
    check(confirmed && boundary.tail_bytes == 0)
}

pub(super) fn extend(root: &Path, state: &Value, pins: &mut IndexSet<String>) -> Result<()> {
    dir(root, "artifacts")?;
    dir(root, "orchestration")?;
    dir(&root.join("orchestration"), "strigoi")?;
    let store = root.join("orchestration/strigoi");
    safety(&store, pins)?;
    let mut groups = HashMap::<String, BTreeMap<u64, Value>>::new();
    archive(&store, |row| {
        let key = hash(&json!([
            row["kind"],
            row["id"],
            row["revision"],
            row["sha256"]
        ]))?;
        let entry = groups.entry(key).or_default();
        check(
            entry
                .insert(row["part"].as_u64().ok_or(BAD)?, row.clone())
                .is_none(),
        )
    })?;
    for group in groups.into_values() {
        let mut digest = Sha256::new();
        let mut expected = Value::Null;
        for (index, (part, row)) in group.into_iter().enumerate() {
            check(part == index as u64)?;
            digest.update(source(root, pins, &row)?);
            expected = row["sha256"].clone();
        }
        check(expected == hex::encode(digest.finalize()))?;
    }
    for reference in [&state["latestPacket"], &state["transition"]["packet"]]
        .into_iter()
        .chain(
            rows(&state["continuityReceipts"])
                .iter()
                .map(|r| &r["packet"]),
        )
        .filter(|r| !r.is_null())
    {
        packet(root, pins, reference)?;
    }
    Ok(())
}
