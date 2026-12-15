use super::{Result, StoreError, files, list, number, require, wire};
use crate::jsjson::{self, js_number_to_index};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub struct WorkerLedgerStore {
    directory: PathBuf,
    writable: bool,
}
impl WorkerLedgerStore {
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.join("threads/turn-ledgers"),
            writable: false,
        }
    }
    pub(super) fn enable_writes(&mut self) {
        self.writable = true;
    }

    // Called while the transcript writer owns hydration. A shadow store
    // reports the rejection but never renames or materializes a cache.
    pub(super) fn quarantine(&self, session: &str, reason: &str) -> Result<()> {
        if self.writable {
            let from = self.directory.join(format!("{session}.json"));
            let reason = reason.to_ascii_lowercase().replace('_', "-");
            let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
            std::fs::rename(
                from,
                self.directory
                    .join(format!("{session}.json.{reason}-{now}")),
            )?;
        }
        Ok(())
    }

    pub fn read(&self, session: &str) -> Result<Option<Value>> {
        require(wire::uuid(session))?;
        let path = self.directory.join(format!("{session}.json"));
        let Some(file) = files::optional(
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path),
        )?
        else {
            return Ok(None);
        };
        let meta = file.metadata()?;
        const MAX: u64 = 8 * 1024 * 1024;
        if !meta.is_file() || meta.len() > MAX {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        file.take(MAX + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX {
            return Err(invalid());
        }
        let raw = jsjson::document(&String::from_utf8_lossy(&bytes)).map_err(|_| invalid())?;
        let mut ledger = validate(session, &raw, false)?;
        let mut result = json!({"completedTurns":ledger["completedTurns"],"canonicalTurns":ledger["canonicalTurns"]});
        result["turns"] = ledger["turns"].take();
        result["instructionTargets"] = ledger["instructionTargets"].take();
        for key in ["providerOccurredThrough", "lastNativeTurn"] {
            if let Some(value) = ledger.get_mut(key) {
                result[key] = value.take();
            }
        }
        Ok(Some(result))
    }
}

fn invalid() -> StoreError {
    StoreError::Invalid("WORKER_LEDGER_INVALID")
}

fn validate(session: &str, raw: &Value, rebuilding: bool) -> Result<Value> {
    let ledger = jsjson::Document(wire::parse("ledger", raw).map_err(|_| {
        if rebuilding {
            StoreError::diagnostic(
                "WORKER_LEDGER_INVALID",
                wire::diagnostics("ledger", raw, false),
                None,
            )
        } else {
            invalid()
        }
    })?);
    let receipts = || {
        list(&ledger, "turns")
            .iter()
            .chain(ledger.get("lastNativeTurn"))
    };
    if ledger["sessionId"] != session || receipts().any(|r| r["sessionId"] != session) {
        return Err(StoreError::Invalid("WORKER_LEDGER_CONFLICT"));
    }
    for receipt in receipts() {
        let data = &receipt["data"];
        if js_number_to_index(&data["turnNumber"])
            .is_none_or(|n| n == 0 || n > number(&ledger, "completedTurns"))
            || !data["semanticTurnId"].is_string()
            || !matches!(
                data["transport"].as_str(),
                Some("provider-native" | "terminal-replay-fallback" | "broker-lifecycle")
            )
        {
            return Err(invalid());
        }
    }
    Ok(ledger.into_value())
}

fn dirty(stored: &Value, merged: &Value) -> bool {
    let targets = list(merged, "instructionTargets");
    if stored.is_null() {
        return numeric(&merged["completedTurns"]) > 0.0 || !targets.is_empty();
    }
    ["completedTurns", "canonicalTurns"]
        .iter()
        .any(|k| numeric(&stored[k]) != numeric(&merged[k]))
        || stored["lastNativeTurn"]["data"]["semanticTurnId"]
            != merged["lastNativeTurn"]["data"]["semanticTurnId"]
        || targets.iter().any(|target| {
            !list(stored, "instructionTargets").iter().any(|old| {
                old["expectedTurn"].as_f64() == target["expectedTurn"].as_f64()
                    && old["instructionId"] == target["instructionId"]
                    && old["renderedAt"] == target["renderedAt"]
            })
        })
}

fn compact(turn: &mut Value) {
    if let Some(text) = turn["text"].as_str() {
        let len = jsjson::utf16_len(text);
        if len > 6000 {
            turn["text"] = format!(
                "[receipt elision; original length {len}]\n{}",
                jsjson::utf16_slice(text, -6000, None)
            )
            .into();
            let original = &mut turn["data"]["receiptOriginalLength"];
            jsjson::discard(original.take());
            *original = len.into();
        }
    }
}

/// Validate exactly what TS would persist, but keep the unelided replay
/// projection. A refused cache is recoverable. A refused rebuild is fatal.
impl WorkerLedgerStore {
    pub(super) fn rebuild(&self, session: &str, stored: &Value, merged: &Value) -> Result<()> {
        if !dirty(stored, merged) {
            return Ok(());
        }
        let mut body = jsjson::Document(jsjson::clone_value(merged));
        body["sessionId"] = session.into();
        if let Some(turns) = body["turns"].as_array_mut() {
            turns.iter_mut().for_each(compact);
        }
        if let Some(native) = body.get_mut("lastNativeTurn") {
            compact(native);
        }
        let validated = jsjson::Document(validate(session, &body, true)?);
        if self.writable {
            files::write_atomic_private_file(
                &self.directory.join(format!("{session}.json")),
                jsjson::stringify(&validated)?,
            )?;
        }
        Ok(())
    }
}

fn numeric(value: &Value) -> f64 {
    value.as_f64().unwrap_or_default()
}
fn ordinal(turn: &Value) -> f64 {
    numeric(&turn["data"]["turnNumber"])
}

pub fn merge_worker_ledgers(stored: &Value, current: &Value) -> Value {
    // JS Map distinguishes fractional ordinals. Keep them through the dirty
    // check so validation can reject an invalid rebuild instead of losing it.
    let mut turns = IndexMap::new();
    for t in list(stored, "turns").iter().chain(list(current, "turns")) {
        if let Some(n) = t["data"]["turnNumber"].as_f64() {
            turns.insert(if n == 0.0 { 0 } else { n.to_bits() }, t);
        }
    }
    let native = stored
        .get("lastNativeTurn")
        .into_iter()
        .chain(current.get("lastNativeTurn"))
        .chain(turns.values().copied())
        .filter(|t| t["data"]["transport"] == "provider-native")
        .max_by(|a, b| ordinal(a).total_cmp(&ordinal(b)));
    turns.sort_by(|_, a, _, b| ordinal(a).total_cmp(&ordinal(b)));
    let max = |key: &str| jsjson::number(numeric(&stored[key]).max(numeric(&current[key])));
    let mut result =
        json!({"completedTurns":max("completedTurns"),"canonicalTurns":max("canonicalTurns")});
    result["turns"] = Value::Array(
        turns
            .values()
            .skip(turns.len().saturating_sub(64))
            .map(|t| jsjson::clone_value(t))
            .collect(),
    );
    if let Some(turn) = native {
        result["lastNativeTurn"] = jsjson::clone_value(turn);
    }
    if let Some(at) = [stored, current]
        .into_iter()
        .filter_map(|row| row["providerOccurredThrough"].as_str())
        .max_by(|a, b| jsjson::utf16_units(a).cmp(jsjson::utf16_units(b)))
    {
        result["providerOccurredThrough"] = at.into();
    }
    result
}
