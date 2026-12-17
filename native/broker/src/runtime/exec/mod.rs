//! Execution resources belong to worker identities, never controller leases.
//! Compose one BrokerExecutionRuntime per writable broker. Filesystem helpers
//! and provider plan construction are synchronous blocking-worker APIs.
mod adapter;
mod broker;
mod client;
mod container;
mod contexts;
mod coordinator;
pub mod credentials;
pub mod git;
mod guest;
mod health;
mod host;
mod journal;
pub mod network;
mod policy;
mod slots;
pub mod workspace;

pub use crate::providers::commands::{CommandRequest, CommandRunner, HostCommandRunner};
use crate::{
    jsjson,
    projection::sessions::valid_uuid,
    runtime::contract::*,
    store::{StoreError, files},
};
pub use adapter::ContainerProviderAdapter;
pub use broker::{BrokerExecutionRuntime, RuntimeOptions};
pub use client::{OrbStackClient, container_name};
pub use container::{ContainerProfile, OrbStackExecutor};
pub use contexts::{BrokerContainerContexts, ContainerContexts, TrustGrant};
pub use coordinator::ExecutionCoordinator;
pub use health::LiveHealth;
pub use host::HostExecutor;
use indexmap::IndexMap;
pub use journal::{ActivitySink, ExecutionStore, Sweep};
use parking_lot::Mutex;
pub use policy::{JobExecutionPolicy, resolve_worker_execution};
use serde_json::{Value, json};
pub use slots::{ExecutionSlotScheduler, Reservation};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const CONTAINER: &str = "orbstack-container";
fn err(code: &'static str) -> RegistryError {
    RegistryError::new(code, code)
}
// Keep the low-level diagnostic on backend APIs. Plain TS errors have
// no public code at the adapter and execution service boundary.
fn launch_error(mut e: RegistryError) -> RegistryError {
    if e.code.starts_with("CONTAINER_")
        || e.code.starts_with("WORKER_NETWORK_")
        || e.code.starts_with("WORKER_EGRESS_")
        || e.code.starts_with("WORKSPACE_")
        || matches!(
            e.code,
            "NATIVE_BINDING_CONFLICT" | "EXECUTION_ALREADY_RUNNING" | "EXECUTOR_MISMATCH"
        )
    {
        e.code = "INTERNAL_ERROR";
    }
    e
}
fn store_err(e: StoreError) -> RegistryError {
    RegistryError::new(e.code(), e.to_string())
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn parse(s: &str) -> Result<Value> {
    jsjson::parse(s).map_err(|_| err("INVALID_JSON"))
}
fn encode(v: &Value) -> Result<String> {
    jsjson::stringify(v).map_err(|_| err("INVALID_JSON"))
}
fn read(path: &Path) -> Result<Value> {
    parse(&std::fs::read_to_string(path)?)
}
fn atomic(path: &Path, body: impl AsRef<[u8]>) -> Result<()> {
    files::write_atomic_private_file(path, body).map_err(store_err)
}
fn mkdir(path: &Path) -> Result<()> {
    files::ensure_private_directory(path).map_err(store_err)
}
fn uuid(s: &str) -> Result<&str> {
    if valid_uuid(s) {
        Ok(s)
    } else {
        Err(err("INVALID_REQUEST"))
    }
}
fn hex_id(id: &str, len: usize) -> bool {
    id.len() == len
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
fn now() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}
fn iso(ms: i64) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    time::OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000)
        .expect("wall clock")
        .format(fmt)
        .expect("UTC")
}
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(std::io::Error::other)?
}
fn check(signal: &CancellationToken) -> Result<()> {
    if signal.is_cancelled() {
        Err(err("EXECUTION_QUEUE_CANCELLED"))
    } else {
        Ok(())
    }
}
#[cfg(test)]
mod tests;
