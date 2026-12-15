//! JSON.stringify enumerates array-index keys first, in ascending order, then
//! all other keys in insertion order. Apply this recursively to dynamic payloads.
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;

pub(super) struct Js<'a>(pub &'a Value);

fn array_index(key: &str) -> Option<u32> {
    if !key.as_bytes().first()?.is_ascii_digit() || (key.starts_with('0') && key.len() > 1) {
        return None;
    }
    key.parse::<u32>().ok().filter(|n| *n != u32::MAX)
}

impl Serialize for Js<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize(self.0, serializer)
    }
}

pub(super) fn serialize<S: Serializer>(value: &Value, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Value::Array(values) => serializer.collect_seq(values.iter().map(Js)),
        Value::Object(fields) => {
            let mut map = serializer.serialize_map(Some(fields.len()))?;
            // Avoid sorting or copying the usual string-keyed broker objects.
            if fields.keys().any(|key| array_index(key).is_some()) {
                let mut entries: Vec<_> = fields.iter().collect();
                entries.sort_by_key(|(key, _)| array_index(key).unwrap_or(u32::MAX));
                for (key, value) in entries {
                    map.serialize_entry(key, &Js(value))?;
                }
            } else {
                for (key, value) in fields {
                    map.serialize_entry(key, &Js(value))?;
                }
            }
            map.end()
        }
        scalar => scalar.serialize(serializer),
    }
}

// Explicit client re-encoding (e.g. the TS codec oracle) is the only consumer
// here. Incoming requests and server replies never go through this path.
pub(super) fn serialize_params<S: Serializer>(
    raw: &serde_json::value::RawValue,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match serde_json::from_str::<Value>(raw.get()) {
        Ok(value) => serialize(&value, serializer),
        Err(_) => raw.serialize(serializer),
    }
}
