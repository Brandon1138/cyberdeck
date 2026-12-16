//! Server-side wire contract from src/broker/protocol/{frames,jsonl}.ts.
mod jsonl;
mod validate;
mod value;

pub use jsonl::{JsonlDecoder, WireFrame, encode_frame};
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::{Value, value::RawValue};

#[derive(Debug, Serialize)]
pub struct RequestFrame {
    pub id: u64,
    pub method: String,
    #[serde(serialize_with = "value::serialize_params")]
    pub params: Box<RawValue>,
}

impl PartialEq for RequestFrame {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.method == other.method
            && self.params.get() == other.params.get()
    }
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum ClientFrame {
    Request(RequestFrame),
    Input {
        session_id: String,
        data: String,
    },
    Resize {
        session_id: String,
        cols: u64,
        rows: u64,
    },
    Detach {
        session_id: String,
    },
}

#[derive(Debug, PartialEq, thiserror::Error, Serialize)]
#[error("{message}")]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

impl RpcError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn invalid_frame(message: impl Into<String>) -> Self {
        Self::new("INVALID_FRAME", message)
    }
}

pub type MethodResult = Result<Value, RpcError>;

#[derive(Debug, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum ServerFrame {
    FleetInvalidated,
    /// JSON.stringify drops an undefined result, but preserves an explicit null.
    #[serde(rename = "response")]
    OmittedResult(#[serde(serialize_with = "serialize_omitted")] u64),
    Response {
        id: u64,
        #[serde(flatten, serialize_with = "serialize_outcome")]
        outcome: MethodResult,
    },
    Output {
        session_id: String,
        data: String,
    },
    SessionEnded {
        session_id: String,
        exit_code: i64,
    },
    SessionFailed {
        session_id: String,
        code: String,
        message: String,
    },
    Event {
        #[serde(serialize_with = "value::serialize")]
        event: Value,
    },
    LocalWorkerTelemetry {
        #[serde(serialize_with = "value::serialize")]
        snapshot: Value,
    },
    ProtocolError(RpcError),
}

fn serialize_omitted<S: Serializer>(id: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(2))?;
    map.serialize_entry("id", id)?;
    map.serialize_entry("ok", &true)?;
    map.end()
}

// The wire discriminator is a boolean. Keep it coupled to the payload, including null results.
fn serialize_outcome<S: Serializer>(
    result: &MethodResult,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(2))?;
    map.serialize_entry("ok", &result.is_ok())?;
    match result {
        Ok(value) => map.serialize_entry("result", &value::Js(value))?,
        Err(error) => map.serialize_entry("error", error)?,
    }
    map.end()
}
