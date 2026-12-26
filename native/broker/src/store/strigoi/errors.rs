//! Translate at the boundary that knows which TS store threw. A coordination
//! diagnostic carries its RPC code. Ordinary journals instead expose either
//! JSON.parse, ZodError.message (an ordered array), or a plain Error.
use super::super::bindings::node;
use super::*;
use std::io::Read;

/// Keep exhausted read races separate from invalid rows and ambiguous writes.
/// Name the projection without exposing an absolute state or provider path.
pub(super) fn evidence_read(source: &str, error: StoreError) -> StoreError {
    match error {
        StoreError::Changed(_) => diagnostic(
            "JOURNAL_CHANGED",
            format!("{source} changed during evidence validation"),
        ),
        error => error,
    }
}

pub(super) fn ordinary(error: StoreError) -> StoreError {
    match error {
        StoreError::Diagnostic {
            code: "STORE_CORRUPT",
            message,
            ..
        } if message.starts_with("[\n") => diagnostic("INVALID_REQUEST", message),
        StoreError::Invalid(label) if label.starts_with("INSTRUCTION_") => plain(label),
        other => other,
    }
}

/// The instruction store reports a JSON.parse failure as an INTERNAL_ERROR
/// diagnostic without a line (its RPC code, as in TS). Strigoi holds render
/// that same failure as `SyntaxError: ...`, so restore the syntax class here.
/// Only the fold's syntax path produces that shape from `InstructionStore::list`.
pub(super) fn instruction_syntax(error: StoreError) -> StoreError {
    match error {
        StoreError::Diagnostic {
            code: "INTERNAL_ERROR",
            message,
            line: None,
        } => StoreError::Diagnostic {
            code: "STORE_CORRUPT",
            message,
            line: None,
        },
        other => other,
    }
}

pub(super) fn optional(path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(mut file) = files::optional(std::fs::File::open(path))
        .map_err(|e| node::failure(e.into(), "open", Some(path)))?
    else {
        return Ok(None);
    };
    let mut body = Vec::new();
    file.read_to_end(&mut body)
        .map_err(|e| node::failure(e.into(), "read", None))?;
    Ok(Some(body))
}

fn coordination(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::Diagnostic {
            code: "STORE_CORRUPT" | "DUPLICATE_TRANSACTION_ID" | "SCHEMA_VERSION_UNSUPPORTED",
            line: Some(_),
            ..
        }
    )
}

pub(crate) fn rpc_code(error: &StoreError) -> &'static str {
    match error {
        _ if coordination(error) => error.code(),
        StoreError::Diagnostic {
            code: "STORE_CORRUPT",
            ..
        } => "INTERNAL_ERROR",
        StoreError::Diagnostic { code, .. } if *code != "NATIVE_SOURCE_MISSING" => code,
        StoreError::Invalid(code) if code.starts_with("STRIGOI_") => code,
        _ => "INTERNAL_ERROR",
    }
}

// Zod overrides toString: String(error) is the bare issue array.
pub(super) fn detail(error: &StoreError) -> String {
    if error.code() == "INVALID_REQUEST" {
        return error.to_string();
    }
    format!("{}: {error}", class(error))
}

fn class(error: &StoreError) -> &'static str {
    if coordination(error) {
        return "WorkerCoordinationStoreError";
    }
    match error.code() {
        "STRIGOI_CORRUPT_PINS" | "STRIGOI_MISSING_PIN_INDEX" => "StrigoiArchiveError",
        "STRIGOI_CORRUPT_STATE" | "STRIGOI_SESSION_CONFLICT" => "StrigoiStoreError",
        "ATTENTION_CORRUPT" => "AttentionError",
        "STORE_CORRUPT" if matches!(error, StoreError::Diagnostic { line: None, .. }) => {
            "SyntaxError"
        }
        "SCHEMA_VERSION_UNSUPPORTED" => "ArtifactStoreError",
        s if s.starts_with("ARTIFACT_") => "ArtifactStoreError",
        _ => "Error",
    }
}
