//! JSON.stringify enumerates array-index keys first, in ascending order, then
//! all other keys in insertion order. Apply this recursively to dynamic payloads.
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;
use serde_json::ser::{Formatter, Serializer as JsonSerializer};
use std::io::{self, Write};

pub(crate) struct Js<'a>(pub &'a Value);

pub(super) fn array_index(key: &str) -> Option<u32> {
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

pub(crate) fn serialize<S: Serializer>(value: &Value, serializer: S) -> Result<S::Ok, S::Error> {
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

pub fn stringify(value: &Value) -> serde_json::Result<String> {
    String::from_utf8(to_vec(&Js(value))?).map_err(serde::ser::Error::custom)
}

/// Encode a typed envelope. Dynamic fields use Js for property enumeration.
pub(crate) fn to_vec(value: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut serializer = JsonSerializer::with_formatter(&mut bytes, JsFormatter);
    value.serialize(serde_stacker::Serializer::new(&mut serializer))?;
    Ok(bytes)
}

// JSON.stringify emits integral doubles without ".0", and switches to exponent
// notation outside [1e-6, 1e21). This matters for nested params, telemetry and results.
struct JsFormatter;

impl Formatter for JsFormatter {
    fn write_string_fragment<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        value: &str,
    ) -> io::Result<()> {
        super::strings::fragment(writer, value)
    }

    fn write_u64<W: ?Sized + Write>(&mut self, writer: &mut W, value: u64) -> io::Result<()> {
        if value > super::MAX_SAFE_INTEGER {
            self.write_f64(writer, value as f64)
        } else {
            serde_json::ser::CompactFormatter.write_u64(writer, value)
        }
    }

    fn write_i64<W: ?Sized + Write>(&mut self, writer: &mut W, value: i64) -> io::Result<()> {
        if value.unsigned_abs() > super::MAX_SAFE_INTEGER {
            self.write_f64(writer, value as f64)
        } else {
            serde_json::ser::CompactFormatter.write_i64(writer, value)
        }
    }

    fn write_f64<W: ?Sized + Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(ryu_js::Buffer::new().format_finite(value).as_bytes())
    }

    fn write_f32<W: ?Sized + Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        self.write_f64(writer, f64::from(value))
    }
}
