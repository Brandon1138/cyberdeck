//! Controller-scoped atomic attention records. Never trust a cached epoch.
use super::{Result, StoreError, files, list, number, string, wire};
use crate::jsjson;
use parking_lot::ReentrantMutex;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

type Gate = ReentrantMutex<()>;
pub(crate) fn authority(root: &Path) -> Result<Arc<Gate>> {
    super::OrchestratorStore::authority(root)
}

fn path(root: &Path, cid: &str) -> PathBuf {
    root.join("orchestration/attention-v1").join(format!(
        "{}.json",
        wire::digest(jsjson::node_utf8(cid).as_bytes())
    ))
}

fn read(root: &Path, file: &Path, cid: Option<&str>) -> Result<Option<Value>> {
    let Some(bytes) = files::optional(fs::read(file))? else {
        return Ok(None);
    };
    let parsed = jsjson::document(&String::from_utf8_lossy(&bytes))
        .ok()
        .and_then(|v| normalize(&v));
    parsed
        .filter(|r| {
            r["controllerId"]
                .as_str()
                .is_some_and(|id| path(root, id) == file && cid.is_none_or(|key| key == id))
        })
        .map(Some)
        .ok_or_else(|| {
            StoreError::diagnostic(
                "ATTENTION_CORRUPT",
                format!(
                    "Invalid attention record at {}; recovery is held",
                    file.display()
                ),
                None,
            )
        })
}
pub(crate) fn get(root: &Path, cid: &str) -> Result<Option<Value>> {
    read(root, &path(root, cid), Some(cid))
}
/// Startup must validate every committed file. After startup, an individual
/// failing controller must not prevent observations of other active waits.
pub fn list_records(root: &Path) -> Result<Vec<Value>> {
    iter_records(root)?.collect()
}

pub(crate) fn iter_records(root: &Path) -> Result<impl Iterator<Item = Result<Value>> + '_> {
    let entries = files::optional(fs::read_dir(root.join("orchestration/attention-v1")))?;
    let mut paths = entries
        .into_iter()
        .flatten()
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths
        .into_iter()
        .filter(|file| {
            file.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
                .is_some_and(hash)
        })
        .filter_map(move |file| read(root, &file, None).transpose()))
}

/// None requests a new prepare pass. A lost sync result never becomes an in-memory commit.
#[cfg(test)]
pub(crate) fn publish(
    root: &Path,
    cid: &str,
    prior: Option<&Value>,
    next: &Value,
) -> Result<Option<Value>> {
    publish_observed(
        root,
        cid,
        prior,
        next,
        &super::strigoi::StrigoiStore::new(root),
    )
}

fn sessions(record: &Value) -> Vec<String> {
    std::iter::once(&record["actorSessionId"])
        .chain(
            list(&record["statement"], "targets")
                .iter()
                .map(|t| &t["sessionId"]),
        )
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

// Revert only fields that a cancellation may legitimately change. A changed
// target, epoch, coverage, statement or authority must reserve references.
fn cancellation(prior: &Value, next: &Value) -> bool {
    if next["status"] != "cancelled" {
        return false;
    }
    let mut copy = next.clone();
    fn restore(copy: &mut Value, prior: &Value, field: &str) {
        if let Some(value) = prior.get(field) {
            copy[field] = value.clone();
        } else if let Some(obj) = copy.as_object_mut() {
            obj.shift_remove(field);
        }
    }
    for field in [
        "status",
        "updatedAt",
        "cancelledAt",
        "cancelReason",
        "pendingIntent",
    ] {
        restore(&mut copy, prior, field);
    }
    if prior.get("lastWake").is_some() && copy["lastWake"]["holdReason"] == "attention-cancelled" {
        restore(&mut copy["lastWake"], &prior["lastWake"], "holdReason");
    }
    normalize(&copy).as_ref() == Some(prior)
}

pub(crate) fn publish_observed(
    root: &Path,
    cid: &str,
    prior: Option<&Value>,
    next: &Value,
    evidence: &super::strigoi::StrigoiStore,
) -> Result<Option<Value>> {
    let next = normalize(next).ok_or(StoreError::Invalid("ATTENTION_CORRUPT"))?;
    let gate = authority(root)?;
    let _guard = gate.lock();
    if get(root, cid)?.as_ref() != prior {
        return Ok(None);
    }
    if string(&next, "controllerId")? != cid {
        return Err(StoreError::diagnostic(
            "ATTENTION_CORRUPT",
            "Controller identity mismatch",
            None,
        ));
    }
    if prior != Some(&next) {
        let ids = sessions(&next);
        let guard = if prior.is_some_and(|r| cancellation(r, &next)) {
            &[][..]
        } else {
            &ids
        };
        evidence.publishing(guard, |controller| {
            if let Some(old) = prior {
                evidence.record(
                    "attention",
                    string(old, "epoch")?,
                    old,
                    &sessions(old),
                    controller,
                )?;
            }
            files::write_atomic_private_file(&path(root, cid), wire::line(&next)?)?;
            evidence.record(
                "attention",
                string(&next, "epoch")?,
                &next,
                &ids,
                controller,
            )
        })?;
    }
    Ok(Some(next))
}

fn hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
pub(crate) fn timestamp(s: &str) -> bool {
    s.len() >= 20
        && s.as_bytes()[10] == b'T'
        && s.as_bytes()[16] == b':'
        && s.as_bytes()[17] < b'6'
        && s.ends_with('Z')
        && time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).is_ok()
}

// Ordered, strict Zod objects. The suffix '?' is optional. Field order matters
// on every replacement, even when upgrading an existing record with new keys.
fn fields(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "record" => {
            "schemaVersion:one controllerId:short actorSessionId:id bindingKey:str epoch:id armMutationId:id armRequestHash:hash statement:statement authorities:authorities status:armed|cancelled recovery:ready|held-missing-process armedAt:time updatedAt:time actorTurnFloor:uint succession:succession? cancelledAt:time? cancelReason:text? snapshotId:hash coverage:coverage gaps:gaps decision:decision? pendingIntent:intent? reviewNotifiedAt:time? lastWake:wake? readSequence:uint receipts:receipts consumption:consumption?"
        }
        "statement" => "objective:text targets:targets nextAction:text reviewAt:time?",
        "target" => "sessionId:id completionTarget:positive",
        "authority" => "sessionId:id leaseVersion:positive cwd:str",
        "succession" => {
            "previousActor:id previousEpoch:id transitionId:str pendingMessageId:id? pendingInstructionId:id?"
        }
        "coverage" => {
            "captured:points evaluated:points noticed:points submitted:points consumed:points scheduled:points? rendered:points? initiated:points?"
        }
        "point" => "sessionId:id eventOrdinal:uint completionTurn:uint truthKey:hash",
        "gap" => "sessionId:id reason:supervision-lost|worker-missing|completion-unavailable",
        "decision" => {
            "snapshotId:hash outcome:WAKE|DO_NOT_WAKE|FALLBACK_WAKE coverage:points at:time inputId:hash? reason:reason?"
        }
        "intent" => {
            "epoch:id messageId:id coverage:points createdAt:time instructionId:id? readSequenceFloor:uint?"
        }
        "wake" => {
            "epoch:id messageId:id instructionId:id? intendedAt:time scheduledAt:time? renderedAt:time? submittedAt:time? initiatedAt:time? expectedTurn:uint? consumedAt:time? progressAt:time? dormantAt:time? holdReason:hold?"
        }
        "receipt" => {
            "id:id epoch:id sequence:positive coverage:points notificationIds:ids createdAt:time acknowledgedAt:time?"
        }
        "consumption" => "receiptId:id sequence:positive coverage:points at:time",
        _ => return None,
    })
}

fn parse(kind: &str, v: &Value) -> Option<Value> {
    if let Some(spec) = fields(kind) {
        let input = v.as_object()?;
        let mut out = json!({});
        for field in spec.split_whitespace() {
            let (name, ty) = field.split_once(':')?;
            if !input.contains_key(name) && ty.ends_with('?') {
                continue;
            }
            out[name] = parse(ty.trim_end_matches('?'), input.get(name)?)?;
        }
        return (out.as_object()?.len() == input.len()).then_some(out);
    }
    if let Some((element, min, max)) = match kind {
        "targets" => Some(("target", 1, 32)),
        "authorities" => Some(("authority", 1, 32)),
        "points" => Some(("point", 0, 32)),
        "gaps" => Some(("gap", 0, 64)),
        "receipts" => Some(("receipt", 0, 8)),
        "ids" => Some(("id", 0, 50)),
        _ => None,
    } {
        let items = v.as_array()?;
        if !(min..=max).contains(&items.len()) {
            return None;
        }
        let mut seen = HashSet::new();
        if matches!(kind, "targets" | "points")
            && items.iter().any(|r| !seen.insert(r["sessionId"].as_str()))
        {
            return None;
        }
        return items
            .iter()
            .map(|item| parse(element, item))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array);
    }
    if matches!(kind, "one" | "uint" | "positive") {
        let n = jsjson::js_number_to_index(v)?;
        return (kind == "uint" || kind == "positive" && n > 0 || n == 1).then(|| json!(n));
    }
    let mut s = v.as_str()?;
    if kind == "text" {
        s = wire::trim(s);
    }
    let len = jsjson::utf16_len(s);
    let valid = match kind {
        // Zod accepts the max UUID only as the literal lowercase spelling.
        "id" => {
            const MAX: &str = "ffffffff-ffff-ffff-ffff-ffffffffffff";
            wire::uuid(s) && (s == MAX || !s.eq_ignore_ascii_case(MAX))
        }
        "hash" => hash(s),
        "time" => timestamp(s),
        "str" => len > 0,
        "text" => (1..=1024).contains(&len),
        "short" => (1..=256).contains(&len),
        "reason" => (1..=128).contains(&len),
        "hold" => len <= 256,
        _ => kind.contains('|') && kind.split('|').any(|opt| opt == s),
    };
    valid.then(|| json!(s))
}

fn normalize(value: &Value) -> Option<Value> {
    let row = parse("record", value)?;
    let targets: HashSet<_> = list(&row["statement"], "targets")
        .iter()
        .map(|r| r["sessionId"].as_str())
        .collect();
    let exact = |entries: &[Value]| {
        entries.len() == targets.len()
            && entries
                .iter()
                .map(|r| r["sessionId"].as_str())
                .collect::<HashSet<_>>()
                == targets
    };
    let heads = list(&row["coverage"], "captured");
    if !exact(list(&row, "authorities"))
        || !exact(heads)
        || list(&row, "gaps")
            .iter()
            .any(|g| !targets.contains(&g["sessionId"].as_str()))
    {
        return None;
    }
    let mut ids = HashSet::new();
    let receipts = list(&row, "receipts");
    for r in receipts {
        if !ids.insert(r["id"].as_str())
            || r["epoch"] != row["epoch"]
            || number(r, "sequence") > number(&row, "readSequence")
        {
            return None;
        }
    }
    let coverage = row["coverage"]
        .as_object()?
        .values()
        .chain(receipts.iter().map(|r| &r["coverage"]))
        .chain(
            ["decision", "pendingIntent", "consumption"]
                .iter()
                .filter_map(|k| row[k].get("coverage")),
        );
    for points in coverage {
        for p in points.as_array()? {
            let head = heads.iter().find(|h| h["sessionId"] == p["sessionId"])?;
            if number(p, "eventOrdinal") > number(head, "eventOrdinal")
                || number(p, "completionTurn") > number(head, "completionTurn")
            {
                return None;
            }
        }
    }
    if row.get("pendingIntent").is_some()
        && (row["status"] != "armed" || row["pendingIntent"]["epoch"] != row["epoch"])
        || row["status"] == "cancelled"
            && (row.get("cancelledAt").is_none() || row.get("cancelReason").is_none())
    {
        return None;
    }
    Some(row)
}
