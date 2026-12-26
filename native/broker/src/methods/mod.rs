//! Phase-1 read methods. Ownership: `sessions` = track R3a, `agents` = track R3b.
//! Each submodule exposes `register(&mut MethodRegistry, Arc<ReadContext>)`.
pub mod activity;
pub mod agents;
pub mod control;
pub mod fleet_projects;
pub(crate) mod health;
pub mod leases;
pub(crate) mod matters;
pub mod notify;
pub mod orchestrators;
pub mod session_io;
pub mod sessions;
pub mod strigoi;

use crate::{jsjson, protocol::RpcError};
use serde_json::{Value, value::RawValue};

/// Only handlers with a schema decode params. The router hands us the
/// original fragment. Direct callers may supply a JS-decoded value.
pub trait RequestParams {
    fn decode(&self) -> Result<jsjson::Document, RpcError>;
}

impl RequestParams for RawValue {
    fn decode(&self) -> Result<jsjson::Document, RpcError> {
        jsjson::document(self.get()).map_err(|e| RpcError::new("INVALID_REQUEST", e.to_string()))
    }
}

impl RequestParams for Box<RawValue> {
    fn decode(&self) -> Result<jsjson::Document, RpcError> {
        self.as_ref().decode()
    }
}

impl RequestParams for Value {
    fn decode(&self) -> Result<jsjson::Document, RpcError> {
        Ok(jsjson::Document(jsjson::clone_value(self)))
    }
}

// ZodError.message is itself JSON text. A lone unit in a strict object's
// unknown key must become six printable characters *inside* the message,
// before the RPC encoder quotes the message a second time.
fn invalid(issues: &[Value]) -> RpcError {
    use std::fmt::Write;
    let pretty = jsjson::pretty(issues).unwrap_or_default();
    if pretty.is_ascii() {
        return RpcError::new("INVALID_REQUEST", pretty);
    }
    let mut message = String::with_capacity(pretty.len());
    for c in char::decode_utf16(jsjson::utf16_units(&pretty)) {
        match c {
            Ok(c) => message.push(c),
            Err(e) => {
                let _ = write!(message, "\\u{:04x}", e.unpaired_surrogate());
            }
        }
    }
    RpcError::new(
        "INVALID_REQUEST",
        jsjson::from_utf16(message.encode_utf16()),
    )
}
