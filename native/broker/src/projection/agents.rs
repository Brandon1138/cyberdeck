//! Agent-facing projections for an immutable copy. No lock database, append,
//! recovery side effect or provider discovery belongs on these read paths.
mod actors;
mod catalog;
mod control;
mod events;
mod migration;
mod notifications;
mod packets;
mod pages;
mod pins;
mod records;
mod scout;
mod workflows;

use super::context::ReadContext;
use crate::protocol::{MethodResult, RpcError};
use crate::store::{
    self, InstructionStore, OrchestratorNotificationStore, OrchestratorStore, ThreadTranscriptStore,
};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

type Result<T> = std::result::Result<T, RpcError>;
type Rows = IndexMap<String, Value>;
type Lazy<T> = OnceLock<Result<T>>;

pub(crate) struct Agents {
    ctx: Arc<ReadContext>,
    started: i64,
    bindings: Mutex<OrchestratorStore>,
    instructions: Mutex<InstructionStore>,
    transcript: Mutex<ThreadTranscriptStore>,
    cursors: Mutex<HashMap<(String, String, String), u64>>,
    catalog: Lazy<catalog::Catalog>,
    inbox: Lazy<notifications::Inbox>,
    events: Lazy<events::Events>,
    control: Lazy<control::Control>,
    runs: Lazy<Rows>,
    messages: Lazy<HashMap<String, Vec<Value>>>,
    config: Lazy<Value>,
}

impl Agents {
    pub(crate) fn new(ctx: Arc<ReadContext>) -> Self {
        let path = &ctx.state_dir;
        Self {
            started: now(),
            bindings: Mutex::new(OrchestratorStore::new(path)),
            instructions: Mutex::new(InstructionStore::new(path)),
            transcript: Mutex::new(ThreadTranscriptStore::new(path)),
            cursors: Mutex::default(),
            catalog: OnceLock::new(),
            inbox: OnceLock::new(),
            events: OnceLock::new(),
            control: OnceLock::new(),
            runs: OnceLock::new(),
            messages: OnceLock::new(),
            config: OnceLock::new(),
            ctx,
        }
    }
    fn root(&self) -> &Path {
        &self.ctx.state_dir
    }
    fn config(&self) -> Result<&Value> {
        cached(&self.config, || {
            match std::fs::read(self.root().join("config.json")) {
                Ok(bytes) => serde_json::from_slice(&bytes).map_err(internal),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
                Err(e) => Err(internal(e)),
            }
        })
    }
    pub(crate) fn instructions(&self, p: &Value) -> MethodResult {
        let rows = self
            .instructions
            .lock()
            .list(p["targetSessionId"].as_str())
            .map_err(store_error)?;
        Ok(Value::Array(rows))
    }
}

fn cached<T>(cell: &Lazy<T>, init: impl FnOnce() -> Result<T>) -> Result<&T> {
    cell.get_or_init(init)
        .as_ref()
        .map_err(|e| RpcError::new(&e.code, &e.message))
}
fn store_error(e: store::StoreError) -> RpcError {
    RpcError::new(e.code(), e.to_string())
}
fn internal(e: impl ToString) -> RpcError {
    RpcError::new("INTERNAL_ERROR", e.to_string())
}
fn code(s: &str) -> RpcError {
    RpcError::new(s, s)
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn num(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default()
}
fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn select(v: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&k| v.get(k).map(|value| (k.to_owned(), value.clone())))
            .collect(),
    )
}
fn extend(out: &mut Value, v: &Value, keys: &[&str]) {
    for &k in keys {
        if let Some(value) = v.get(k) {
            out[k] = value.clone()
        }
    }
}
fn digest(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}
fn millis(v: &Value) -> i64 {
    OffsetDateTime::parse(text(v), &Rfc3339)
        .map_or(0, |t| (t.unix_timestamp_nanos() / 1_000_000) as i64)
}
fn now() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}
fn iso(ms: i64) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|v| v.format(fmt).ok())
        .unwrap_or_default()
}
fn prefix(s: &str, units: usize) -> String {
    String::from_utf16_lossy(&s.encode_utf16().take(units).collect::<Vec<_>>())
}
fn truncate(s: &str, limit: usize) -> String {
    if limit == 0 {
        String::new()
    } else if s.encode_utf16().count() <= limit {
        s.to_owned()
    } else {
        format!("{}…", prefix(s, limit - 1))
    }
}
