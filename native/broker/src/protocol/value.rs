pub(super) use crate::jsjson::{Js, serialize};
use serde::Serializer;

// Explicit client re-encoding (e.g. the TS codec oracle) is the only consumer
// here. Incoming requests and server replies never go through this path.
pub(super) fn serialize_params<S: Serializer>(
    raw: &serde_json::value::RawValue,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let value = crate::jsjson::for_wire(raw).map_err(serde::ser::Error::custom)?;
    serialize(&value, serializer)
}
