use super::{Result, Sessions, StoreError, number, text, valid_uuid};
use crate::{jsjson, projection::shared::valid_datetime, store::complete_jsonl_lines};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

pub(super) fn telemetry(root: &Path, config: &Value) -> Value {
    if config["enabled"] != true {
        return json!({"enabled":false});
    }
    let path = root.join("activity/telemetry-budget.json");
    match budget(&path, config) {
        Some((day, used, cap)) => {
            json!({"queued":0,"dropped":0,"budget":{"day":day,"used":used,"cap":cap,"dropped":0}})
        }
        None => json!({"enabled":false,"degraded":true,"code":"TELEMETRY_INITIALIZATION_FAILED"}),
    }
}

fn budget(path: &Path, config: &Value) -> Option<(String, u64, u64)> {
    let cap = config["dailyEnvelopeCap"]
        .as_u64()
        .filter(|n| *n <= 100_000)?;
    // A generic URL passes runtime configuration but the sink additionally
    // insists on TLS, a lowercase hex public key, no password and a project id.
    // Never initialize a transport or include the DSN in an error.
    let (scheme, address) = config["dsn"].as_str()?.trim().split_once("://")?;
    let (authority, project) = address.split(['?', '#']).next()?.split_once('/')?;
    let (key, host) = authority.rsplit_once('@')?;
    let key = key.strip_suffix(':').unwrap_or(key);
    if !scheme.eq_ignore_ascii_case("https")
        || host.is_empty()
        || key.is_empty()
        || !key
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        || project.is_empty()
        || !project.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let body = match fs::read_to_string(path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some((String::new(), 0, cap)),
        Err(_) => return None,
    };
    if body.contains('\n') && !body.ends_with('\n') {
        return None;
    }
    let mut lines = body.split_terminator('\n');
    let first = jsjson::document(lines.next()?).ok()?;
    let day = first["day"].as_str()?.to_owned();
    let mut used = first["used"].as_u64()?;
    let mut seen: HashSet<_> = first["seen"]
        .as_array()?
        .iter()
        .map(|v| Some(v.as_str()?.to_owned()))
        .collect::<Option<_>>()?;
    if first["seen"].as_array()?.len() > 100_000 {
        return None;
    }
    for line in lines {
        let id = jsjson::document(line).ok()?;
        used = used.checked_add(1)?;
        if used > 100_000 || !id.is_null() && !seen.insert(id.as_str()?.to_owned()) {
            return None;
        }
    }
    Some((day, used, cap))
}

fn execution_valid(row: &Value) -> bool {
    let identity = &row["ref"];
    let profile = text(&row["request"]["profile"]);
    let guest = &row["guestOutcome"];
    row["schemaVersion"] == 1
        && ["brokerId", "executionId", "workerId", "sessionId"]
            .iter()
            .all(|k| valid_uuid(text(&identity[k])))
        && number(&identity["generation"]) > 0
        && !text(&identity["workspaceId"]).is_empty()
        && identity
            .get("backendId")
            .is_none_or(|s| !text(s).is_empty())
        && matches!(text(&identity["executor"]), "host" | "orbstack-container")
        && row["request"].as_object().is_some_and(|r| r.len() == 2)
        && profile.len() <= 64
        && profile.starts_with(|c: char| c.is_ascii_lowercase())
        && profile
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && matches!(
            text(&row["phase"]),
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
        && row.get("failure").is_none_or(|v| {
            matches!(
                text(v),
                "prepare" | "start" | "persistence" | "recovery" | "timeout"
            )
        })
        && row.get("cleanupFailed").is_none_or(Value::is_boolean)
        && row.get("manifestRef").is_none_or(|v| !text(v).is_empty())
        && (row.get("guestOutcome").is_none()
            || guest.as_object().is_some_and(|o| o.len() == 2)
                && guest["exitCode"].is_i64()
                && guest["oomKilled"].is_boolean())
        && valid_datetime(text(&row["updatedAt"]))
        && [
            "cleanupEligibleAt",
            "attemptDeadline",
            "renewedLeaseExpiresAt",
        ]
        .iter()
        .all(|k| row.get(k).is_none_or(|v| valid_datetime(text(v))))
}

fn execution_records(root: &Path) -> Result<IndexMap<String, Value>> {
    let mut records: IndexMap<String, Value> = IndexMap::new();
    let broker = match fs::read_to_string(root.join("execution-broker-id")) {
        Ok(id) if valid_uuid(&id) => id,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
        _ => return Err(StoreError::Invalid("EXECUTION_BROKER_MISMATCH")),
    };
    complete_jsonl_lines(&root.join("worker-executions.jsonl"), |line, n| {
        if line.is_empty() {
            return Ok(());
        }
        let mut row = jsjson::document(line)?;
        if !execution_valid(&row) {
            return Err(StoreError::Record {
                code: "Invalid execution record",
                line: n,
            });
        }
        let r = &row["ref"];
        if r["brokerId"] != broker {
            return Err(StoreError::Invalid("EXECUTION_BROKER_MISMATCH"));
        }
        let id = text(&r["sessionId"]).to_owned();
        if row["request"]["executor"] != r["executor"]
            || records.get(&id).is_some_and(|old| {
                ["executionId", "workerId", "executor"]
                    .iter()
                    .any(|k| old["ref"][k] != r[k])
                    || number(&old["ref"]["generation"]) > number(&r["generation"])
                    || old["request"]["profile"] != row["request"]["profile"]
            })
        {
            return Err(StoreError::Invalid("EXECUTION_BINDING_CONFLICT"));
        }
        if let Some(fields) = row.as_object_mut() {
            fields.retain(|k, v| {
                let keep = matches!(
                    k.as_str(),
                    "schemaVersion"
                        | "ref"
                        | "request"
                        | "phase"
                        | "updatedAt"
                        | "failure"
                        | "cleanupFailed"
                        | "cleanupEligibleAt"
                        | "attemptDeadline"
                        | "renewedLeaseExpiresAt"
                        | "guestOutcome"
                        | "manifestRef"
                );
                if !keep {
                    jsjson::discard(v.take());
                }
                keep
            });
        }
        if let Some(fields) = row["ref"].as_object_mut() {
            fields.retain(|k, v| {
                let keep = matches!(
                    k.as_str(),
                    "brokerId"
                        | "executionId"
                        | "workerId"
                        | "sessionId"
                        | "generation"
                        | "executor"
                        | "workspaceId"
                        | "backendId"
                );
                if !keep {
                    jsjson::discard(v.take());
                }
                keep
            });
        }
        records.insert(id, row.into_value());
        Ok(())
    })?;
    Ok(records)
}

pub(super) fn execution(sessions: &Sessions) -> Result<Value> {
    let records = execution_records(&sessions.ctx.state_dir)?;
    let container = sessions.config.get("containerRuntime");
    let mut health =
        json!({"configured":container.is_some(),"reachable":container.is_none(),"failures":0});
    if let Some(config) = container {
        // No gateway or external backend is running in this broker.
        health["slots"] =
            json!({"running":[],"queued":[],"capacity":config["slots"].as_u64().unwrap_or(2)});
        health["profile"] = if config["network"] == "none" {
            json!({"network":"none","supported":false,"reason":"readiness/report gateway and provider APIs require egress; no non-network transport is proved"})
        } else {
            json!({"network":"egress","supported":true})
        };
    }
    health["retainedFailures"] = Value::Array(
        records
            .iter()
            .filter(|(_, r)| r["phase"] == "failed" && r["ref"]["executor"] == "orbstack-container")
            .map(|(id, r)| {
                let mut item = json!({"sessionId":id});
                if let Some(f) = r.get("failure") {
                    item["failure"] = f.clone()
                }
                item["cleanupFailed"] = (r["cleanupFailed"] == true).into();
                if let Some(t) = r.get("cleanupEligibleAt") {
                    item["cleanupEligibleAt"] = t.clone()
                }
                item["registered"] = sessions.catalog.contains_key(id).into();
                item
            })
            .collect(),
    );
    health["records"] = Value::Array(records.into_values().collect());
    Ok(health)
}
