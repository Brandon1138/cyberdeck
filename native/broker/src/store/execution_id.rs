//! WorkerExecutionStore.open runs before runtime reconciliation. The UUID and
//! torn text have a file-only fsync contract (unlike atomic replacements).
use super::{Result, StoreError, files, number, wire};
use crate::jsjson;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use uuid::Uuid;

fn create(path: &Path, text: &str, existing_ok: bool) -> Result<()> {
    let mut file = match OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if existing_ok && e.kind() == ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    file.write_all(text.as_bytes())?;
    files::sync_and_close(file)
}

/// Requires the broker's startup lock. Never mint a replacement for corrupt state.
pub fn open(root: &Path) -> Result<String> {
    files::ensure_private_directory(root)?;
    let identity = root.join("execution-broker-id");
    create(&identity, &Uuid::new_v4().to_string(), true)?;
    let id = String::from_utf8_lossy(&fs::read(identity)?).into_owned();
    if !wire::uuid(&id)
        || (id.eq_ignore_ascii_case("ffffffff-ffff-ffff-ffff-ffffffffffff") && id.contains('F'))
    {
        let msg = jsjson::pretty(&[
            json!({"origin":"string","code":"invalid_format","format":"uuid","pattern":jsjson::UUID_PATTERN,"path":[],"message":"Invalid UUID"}),
        ])?;
        return Err(StoreError::diagnostic("INVALID_REQUEST", msg, None));
    }
    let path = root.join("worker-executions.jsonl");
    let Some(bytes) = files::optional(fs::read(&path))? else {
        return Ok(id);
    };
    let data = String::from_utf8_lossy(&bytes);
    let end = data.rfind('\n').map_or(0, |n| n + 1);
    if end < data.len() {
        create(
            &root.join(format!("execution-torn-tail-{}.txt", Uuid::new_v4())),
            &data[end..],
            false,
        )?;
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        file.set_len(end as u64)?;
        files::sync_and_close(file)?;
    }
    let mut seen = HashMap::new();
    for (n, line) in data[..end].split('\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        let row = jsjson::document(line).map_err(|e| {
            StoreError::diagnostic(
                "STORE_CORRUPT",
                super::replay::syntax(line, &e),
                Some(n + 1),
            )
        })?;
        if !valid(&row) {
            return Err(StoreError::Record {
                code: "Invalid execution record",
                line: n + 1,
            });
        }
        let r = &row["ref"];
        if r["brokerId"] != id {
            return Err(StoreError::Invalid("EXECUTION_BROKER_MISMATCH"));
        }
        let key = (
            r["executionId"].clone(),
            r["workerId"].clone(),
            r["executor"].clone(),
            row["request"]["profile"].clone(),
        );
        let generation = number(r, "generation");
        if r["executor"] != row["request"]["executor"]
            || seen
                .insert(
                    super::string(r, "sessionId")?.to_owned(),
                    (key.clone(), generation),
                )
                .is_some_and(|(prior, gen0)| prior != key || gen0 > generation)
        {
            return Err(StoreError::Invalid("EXECUTION_BINDING_CONFLICT"));
        }
    }
    Ok(id)
}

fn valid(row: &Value) -> bool {
    let r = &row["ref"];
    let req = &row["request"];
    let nonempty = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    let executor = |v: &Value| matches!(v.as_str(), Some("host" | "orbstack-container"));
    let date = |v: &Value| {
        v.as_str().is_some_and(|s| {
            let b = s.as_bytes();
            b.len() >= 20
                && b[10] == b'T'
                && b[16] == b':'
                && b[17] < b'6'
                && s.ends_with('Z')
                && time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
                    .is_ok()
        })
    };
    let profile = req["profile"].as_str().unwrap_or_default();
    row["schemaVersion"] == 1
        && ["brokerId", "executionId", "workerId", "sessionId"]
            .iter()
            .all(|k| r[k].as_str().is_some_and(wire::uuid))
        && number(r, "generation") > 0
        && nonempty(&r["workspaceId"])
        && r.get("backendId").is_none_or(nonempty)
        && executor(&r["executor"])
        && executor(&req["executor"])
        && req.as_object().is_some_and(|o| o.len() == 2)
        && profile.len() <= 64
        && profile
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_lowercase)
        && profile
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && matches!(
            row["phase"].as_str(),
            Some(
                "reserved"
                    | "preparing"
                    | "ready"
                    | "running"
                    | "stopping"
                    | "stopped"
                    | "collecting"
                    | "retained"
                    | "destroyed"
                    | "failed"
            )
        )
        && date(&row["updatedAt"])
        && [
            "cleanupEligibleAt",
            "attemptDeadline",
            "renewedLeaseExpiresAt",
        ]
        .iter()
        .all(|k| row.get(k).is_none_or(date))
        && row.get("manifestRef").is_none_or(nonempty)
        && row.get("cleanupFailed").is_none_or(Value::is_boolean)
        && row.get("failure").is_none_or(|v| {
            matches!(
                v.as_str(),
                Some("prepare" | "start" | "persistence" | "recovery" | "timeout")
            )
        })
        && row.get("guestOutcome").is_none_or(|v| {
            v.as_object().is_some_and(|o| o.len() == 2)
                && v["oomKilled"].is_boolean()
                && v["exitCode"]
                    .as_i64()
                    .is_some_and(|i| i.unsigned_abs() <= jsjson::MAX_SAFE_INTEGER)
        })
}
