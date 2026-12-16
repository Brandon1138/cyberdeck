//! Rust port of the Cyberdeck broker. See handoffs/rust-port-20261215/PLAN.md.
//!
//! Module ownership during Phase 1 (one track per module tree, to keep merges clean):
//! - `protocol`, `server`, `lifecycle`, `paths`  — track R1 (spine)
//! - `store`                                     — track R2 (persistence)
//! - `projection`, `methods`                     — track R3 (read path, Phase 1 wave 2)
pub mod app_server;
pub mod jsjson;
pub mod lifecycle;
pub mod methods;
pub mod nvim;
pub mod paths;
pub mod projection;
pub mod protocol;
pub mod providers;
pub mod runtime;
pub mod server;
pub mod store;
pub mod tmux;

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum BrokerError {
    #[error("A Cyberdeck broker is already starting or running")]
    AlreadyRunning,
    #[error("A Cyberdeck broker is already running")]
    AlreadyListening,
    #[error("Refusing to remove non-socket path {0}")]
    NotSocket(PathBuf),
    #[error("Timed out probing {0}")]
    ProbeTimeout(PathBuf),
    #[error("Invalid Cyberdeck broker config at {0}")]
    InvalidConfig(PathBuf),
    #[error(transparent)]
    Store(#[from] store::StoreError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Timestamp(#[from] time::error::Format),
}

impl BrokerError {
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::AlreadyRunning | Self::AlreadyListening => Some("BROKER_ALREADY_RUNNING"),
            _ => None,
        }
    }
}
