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

use super::shared::{Shared, archive_digest, iso, now_ms as now, source_digest, valid_datetime};
use crate::jsjson;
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

type Result<T> = std::result::Result<T, RpcError>;
type Rows = IndexMap<String, Value>;
type Lazy<T> = OnceLock<Result<T>>;

pub(crate) struct Agents {
    shared: Arc<Shared>,
    started: i64,
    instructions: Mutex<InstructionStore>,
    cursors: Mutex<HashMap<(String, String, String), u64>>,
    catalog: Lazy<catalog::Catalog>,
    inbox: Lazy<notifications::Inbox>,
    events: Lazy<events::Events>,
    control: Lazy<control::Control>,
    runs: Lazy<Rows>,
    messages: Lazy<HashMap<String, Vec<Value>>>,
}

impl Agents {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        let path = &shared.ctx.state_dir;
        Self {
            started: shared.started,
            instructions: Mutex::new(InstructionStore::new(path)),
            cursors: Mutex::default(),
            catalog: OnceLock::new(),
            inbox: OnceLock::new(),
            events: OnceLock::new(),
            control: OnceLock::new(),
            runs: OnceLock::new(),
            messages: OnceLock::new(),
            shared,
        }
    }
    fn root(&self) -> &Path {
        &self.shared.ctx.state_dir
    }
    fn config(&self) -> Result<Arc<jsjson::Document>> {
        self.shared.config().map_err(internal)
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
            out[k] = jsjson::clone_value(value)
        }
    }
}
fn digest(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}
fn millis(v: &Value) -> i64 {
    jsjson::date_parse_ms(text(v)).unwrap_or_default()
}
fn prefix(s: &str, units: usize) -> String {
    jsjson::utf16_slice(s, 0, Some(units as isize))
}
fn truncate(s: &str, limit: usize) -> String {
    if limit == 0 {
        String::new()
    } else if jsjson::utf16_len(s) <= limit {
        s.to_owned()
    } else {
        format!("{}…", prefix(s, limit - 1))
    }
}
