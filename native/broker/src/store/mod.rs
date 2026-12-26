//! Synchronous persistence boundary. Use on a blocking worker, passing the state
//! directory explicitly. Journal instances own their projections, never global state.
use serde_json::Value;
use std::path::Path;
use thiserror::Error;

pub mod artifacts;
pub mod budgets;
pub mod control_leases;
pub mod execution_id;
pub mod files;
pub mod jobs;
pub mod journal;
pub mod lines;
pub mod matters;
mod replay;
pub mod strigoi;
mod wire;
pub mod workflows;
pub use journal::{FullReplay, Journal, JournalFold, JournalSnapshot, ValidatedJournal};
pub use lines::{JsonlOffsetReader, complete_jsonl_lines};

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("{code} at line {line}")]
    Record { code: &'static str, line: usize },
    #[error("{message}")]
    Diagnostic {
        code: &'static str,
        message: String,
        line: Option<usize>,
    },
    #[error("{0}")]
    Changed(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("Timed out acquiring journal exclusivity for {0}")]
    LockTimeout(std::path::PathBuf),
}

impl StoreError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Record { code, .. } | Self::Diagnostic { code, .. } | Self::Invalid(code) => code,
            Self::Changed(_) => "JOURNAL_CHANGED",
            Self::Json(_) => "STORE_CORRUPT",
            Self::Io(_) => "IO",
            Self::Sqlite(_) => "SQLITE",
            Self::LockTimeout(_) => "LOCK_TIMEOUT",
        }
    }
    pub fn line(&self) -> Option<usize> {
        match self {
            Self::Record { line, .. } => Some(*line),
            Self::Diagnostic { line, .. } => *line,
            _ => None,
        }
    }

    fn diagnostic(code: &'static str, message: impl Into<String>, line: Option<usize>) -> Self {
        Self::Diagnostic {
            code,
            message: message.into(),
            line,
        }
    }

    fn at(self, line: usize) -> Self {
        match self {
            Self::Invalid(_) | Self::Json(_) => Self::Record {
                code: self.code(),
                line,
            },
            Self::Diagnostic {
                code,
                message,
                line: None,
            } => Self::diagnostic(code, message, Some(line)),
            other => other,
        }
    }
}

fn corrupt() -> StoreError {
    StoreError::Invalid("STORE_CORRUPT")
}

fn require(condition: bool) -> Result<()> {
    if condition { Ok(()) } else { Err(corrupt()) }
}

fn string<'a>(row: &'a Value, key: &str) -> Result<&'a str> {
    row[key].as_str().ok_or_else(corrupt)
}
fn number(row: &Value, key: &str) -> u64 {
    crate::jsjson::js_number_to_index(&row[key]).unwrap_or_default()
}
fn list<'a>(row: &'a Value, key: &str) -> &'a [Value] {
    row[key].as_array().map_or(&[], Vec::as_slice)
}
fn replay(
    path: &Path,
    skip_blank: bool,
    mut apply: impl FnMut(crate::jsjson::Document) -> Result<()>,
) -> Result<lines::Boundary> {
    complete_jsonl_lines(path, |line, n| {
        if skip_blank && wire::trim(line).is_empty() {
            return Ok(());
        }
        crate::jsjson::document(line)
            .map_err(StoreError::from)
            .and_then(&mut apply)
            .map_err(|e| e.at(n))
    })
}

mod fleet;
mod sessions;
pub use fleet::{FleetDetachStore, FleetPreferenceStore, FleetPreferences};
pub use sessions::SessionStore;
pub use wire::stringify;

fn append_synced(path: &Path, row: &Value) -> Result<()> {
    use std::io::Write;
    let bytes = wire::line(row)?;
    let mut file = files::open_private_append_file(path)?;
    file.write_all(&bytes)?;
    files::sync_and_close(file)
}
pub mod attention;
mod instructions;
mod ledger;
pub mod notices;
pub use instructions::{InstructionStore, InstructionTargetIndex, indexed_instruction_receipt};
pub use ledger::{WorkerLedgerStore, merge_worker_ledgers};
pub mod coordination;
pub mod coordination_write;
pub use coordination::{LeaseStore, WorkerCoordinationState, WorkerCoordinationStore};
pub mod notifications;
pub use notifications::OrchestratorNotificationStore;
mod bindings;
pub mod orchestrator_grants;
pub mod worker_preferences;
pub use bindings::OrchestratorStore;
mod activity;
mod activity_index;
pub(crate) use activity::ActivityRecorder;
pub use activity::AgentActivityStore;
pub mod threads;
pub mod transcript_lines;
pub use threads::{ThreadSegmentIndex, ThreadTranscriptStore};
mod native_sources;
pub mod native_telemetry;
pub mod observation;
pub use native_sources::NativeSources;
mod native_transcript;
mod native_turns;
pub use native_transcript::{BoundSource, NativeTranscriptReader};
mod seen_ids;
