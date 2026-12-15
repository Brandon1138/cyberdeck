use super::{Result, StoreError, files, list, number, require, wire};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub struct WorkerLedgerStore(PathBuf);
impl WorkerLedgerStore {
    pub fn new(directory: &Path) -> Self {
        Self(directory.join("threads/turn-ledgers"))
    }
    pub fn read(&self, session: &str) -> Result<Option<Value>> {
        require(wire::uuid(session))?;
        let path = self.0.join(format!("{session}.json"));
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
        let invalid = || StoreError::Invalid("WORKER_LEDGER_INVALID");
        if !meta.is_file() || meta.len() > MAX {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        file.take(MAX + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX {
            return Err(invalid());
        }
        let raw = serde_json::from_str(&String::from_utf8_lossy(&bytes)).map_err(|_| invalid())?;
        let mut ledger = wire::parse("ledger", &raw).map_err(|_| invalid())?;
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
            if !(1..=number(&ledger, "completedTurns")).contains(&number(data, "turnNumber"))
                || !data["semanticTurnId"].is_string()
                || !matches!(
                    data["transport"].as_str(),
                    Some("provider-native" | "terminal-replay-fallback" | "broker-lifecycle")
                )
            {
                return Err(invalid());
            }
        }
        let mut result = json!({"completedTurns":ledger["completedTurns"],"canonicalTurns":ledger["canonicalTurns"],
            "turns":ledger["turns"].take(),"instructionTargets":ledger["instructionTargets"].take()});
        for key in ["providerOccurredThrough", "lastNativeTurn"] {
            if let Some(value) = ledger.get_mut(key) {
                result[key] = value.take();
            }
        }
        Ok(Some(result))
    }
}

pub fn merge_worker_ledgers(stored: &Value, current: &Value) -> Value {
    let mut turns = IndexMap::new();
    for t in list(stored, "turns").iter().chain(list(current, "turns")) {
        if t["data"]["turnNumber"].is_number() {
            turns.insert(number(&t["data"], "turnNumber"), t);
        }
    }
    let native = stored
        .get("lastNativeTurn")
        .into_iter()
        .chain(current.get("lastNativeTurn"))
        .chain(turns.values().copied())
        .filter(|t| t["data"]["transport"] == "provider-native")
        .max_by_key(|t| number(&t["data"], "turnNumber"));
    turns.sort_keys();
    let tail: Vec<_> = turns
        .values()
        .skip(turns.len().saturating_sub(64))
        .collect();
    let max = |key| number(stored, key).max(number(current, key));
    let mut result = json!({"completedTurns":max("completedTurns"),"canonicalTurns":max("canonicalTurns"),"turns":tail});
    if let Some(turn) = native {
        result["lastNativeTurn"] = turn.clone();
    }
    if let Some(at) = [stored, current]
        .iter()
        .filter_map(|row| row["providerOccurredThrough"].as_str())
        .max()
    {
        result["providerOccurredThrough"] = at.into();
    }
    result
}
