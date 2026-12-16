//! Provider observation. Own one source per live session and serialize its
//! filesystem work on a blocking worker. All roots are explicit.
use crate::store::{Result, StoreError};
use serde_json::Value;

mod activity;
mod adapter;
mod binding;
mod capture;
mod container;
mod cursor;
mod frames;
mod noise;
mod observation;
mod preview;
mod source;
#[cfg(test)]
mod tests;

pub use activity::*;
pub use adapter::*;
pub use binding::ResolvedSource;
pub use capture::{NativeHistory, TurnNativeCapture};
pub use container::{ContainerNativeSource, ContainerObservation};
pub use cursor::NativeActivityCursor;
pub use frames::*;
pub use noise::line_noise_reason;
pub use observation::*;
pub use preview::*;
pub use source::{native_source_lines, open_contained_source};

// P2-MERGE(store): expose native_telemetry and its two functions pub(crate).
// Compile the original implementation until its private visibility is widened.
use crate::store::coordination_write as wire;
#[expect(
    clippy::duplicate_mod,
    reason = "reuse private phase-1 parsers until the store owner exposes them"
)]
#[path = "../../store/native_telemetry.rs"]
mod native_telemetry;

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn index(v: &Value) -> u64 {
    crate::jsjson::js_number_to_index(v).unwrap_or_default()
}
fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn check(ok: bool, code: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(StoreError::Invalid(code))
    }
}
fn strict(v: &Value, fields: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|o| o.keys().all(|k| fields.contains(&k.as_str())))
}
fn uuid(v: &Value) -> bool {
    v.as_str().is_some_and(crate::store::jobs::schema::uuid)
}
fn merge(out: &mut Value, fields: &Value) {
    if let Some(fields) = fields.as_object() {
        for (k, v) in fields {
            out[k] = v.clone();
        }
    }
}
fn space(c: char) -> bool {
    c == '\u{feff}' || c.is_whitespace() && c != '\u{85}'
}
