//! Keep stack growth in serde_stacker and never recurse on discard. In
//! particular, an unknown field, duplicate key, or malformed suffix can
//! discard a fully decoded subtree before the caller even gets the value.
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

/// Own arbitrary JSON with an iterative destructor, including on early returns.
/// Use into_value only to transfer ownership to another guard or a consumer
/// that takes care of discarding unbounded data with [discard].
#[derive(Default)]
pub struct Document(pub Value);
impl std::ops::DerefMut for Document {
    fn deref_mut(&mut self) -> &mut Value {
        &mut self.0
    }
}
impl std::ops::Deref for Document {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.0
    }
}
impl Document {
    pub fn into_value(mut self) -> Value {
        self.0.take()
    }
}
impl Drop for Document {
    fn drop(&mut self) {
        discard(self.0.take());
    }
}

pub fn discard(value: Value) {
    if !value.is_array() && !value.is_object() {
        return;
    }
    let mut pending = vec![value];
    while let Some(node) = pending.pop() {
        match node {
            Value::Array(children) => pending.extend(children),
            Value::Object(children) => pending.extend(children.into_iter().map(|(_, v)| v)),
            _ => {}
        }
    }
}

// Use ordinary string keys even for serde_json's private RawValue token.
// Normalize equivalent numeric spellings in unconstrained metadata too.
struct Decode;
impl<'de> Visitor<'de> for Decode {
    type Value = Document;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_unit<E>(self) -> Result<Document, E> {
        Ok(Document(Value::Null))
    }
    fn visit_bool<E>(self, v: bool) -> Result<Document, E> {
        Ok(Document(v.into()))
    }
    fn visit_str<E>(self, v: &str) -> Result<Document, E> {
        Ok(Document(v.into()))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Document, E> {
        Ok(Document(super::number(v as f64)))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Document, E> {
        Ok(Document(super::number(v as f64)))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Document, E> {
        Ok(Document(super::number(v)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Document, A::Error> {
        let mut array = Document(Value::Array(Vec::new()));
        if let Value::Array(items) = &mut array.0 {
            while let Some(item) = seq.next_element::<Document>()? {
                items.push(item.into_value());
            }
        }
        Ok(array)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Document, A::Error> {
        let mut object = Document(Value::Object(Map::new()));
        if let Value::Object(fields) = &mut object.0 {
            while let Some((key, value)) = map.next_entry::<String, Document>()? {
                if let Some(old) = fields.insert(key, value.into_value()) {
                    discard(old);
                }
            }
        }
        // Numeric own keys precede ordinary properties in Object.values,
        // including the nested schema-version walk before validation.
        if let Value::Object(fields) = &mut object.0
            && fields
                .keys()
                .any(|key| super::emit::array_index(key).is_some())
        {
            let mut entries: Vec<_> = std::mem::take(fields).into_iter().collect();
            entries.sort_by_key(|(key, _)| super::emit::array_index(key).unwrap_or(u32::MAX));
            fields.extend(entries);
        }
        Ok(object)
    }
}
impl<'de> Deserialize<'de> for Document {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(Decode)
    }
}

pub fn document(input: &str) -> serde_json::Result<Document> {
    let json = super::strings::protect(input);
    let mut de = serde_json::Deserializer::from_str(&json);
    de.disable_recursion_limit();
    let value = Document::deserialize(serde_stacker::Deserializer::new(&mut de))?;
    de.end()?;
    Ok(value)
}

/// Return an ordinary Value for bounded schemas. For unbounded data use
/// [document] or release the returned Value with [discard].
pub fn parse(input: &str) -> serde_json::Result<Value> {
    document(input).map(Document::into_value)
}

pub(crate) fn document_reader(mut input: impl std::io::Read) -> serde_json::Result<Document> {
    let mut buffer = Vec::new();
    input
        .read_to_end(&mut buffer)
        .map_err(serde_json::Error::io)?;
    document(&String::from_utf8_lossy(&buffer))
}

pub fn parse_slice(input: &[u8]) -> serde_json::Result<Value> {
    parse(&String::from_utf8_lossy(input))
}

/// Borrow validated raw fields without decoding user-supplied params. The
/// RawValue scanner is iterative and preserves even overflowing JS numbers.
pub(crate) fn raw<'a, T: Deserialize<'a>>(input: &'a str) -> serde_json::Result<T> {
    serde_json::from_str(input)
}

pub(crate) fn string(input: &str) -> serde_json::Result<String> {
    serde_json::from_str(&super::strings::protect(input))
}

// A RawValue map still decodes property names. Decode them through the same
// surrogate boundary without rewriting a single byte of the borrowed values.
#[derive(Eq, PartialEq, Hash)]
pub(crate) struct Key(pub String);
impl std::borrow::Borrow<str> for Key {
    fn borrow(&self) -> &str {
        &self.0
    }
}
impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let quoted = <&serde_json::value::RawValue>::deserialize(de)?;
        string(quoted.get())
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

/// For explicit client-frame re-encoding only. JSON.parse can turn an
/// overflowing number into Infinity, which JSON.stringify emits as null.
/// The raw params used for dispatch always keep the original spelling.
pub(crate) fn for_wire(raw: &serde_json::value::RawValue) -> serde_json::Result<Document> {
    let source = raw.get();
    let error = match document(source) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    // This is a validated RawValue. Skip string literals and replace only
    // overflowing numeric tokens. Store validators must never coerce to null.
    let mut output = String::new();
    let b = source.as_bytes();
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                while i < b.len() && matches!(b[i], b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E')
                {
                    i += 1;
                }
                if source[start..i].parse::<f64>().is_ok_and(f64::is_infinite) {
                    output.push_str(&source[copied..start]);
                    output.push_str("null");
                    copied = i;
                }
            }
            _ => i += 1,
        }
    }
    if copied == 0 {
        return Err(error);
    }
    output.push_str(&source[copied..]);
    document(&output)
}

/// Schema-free data such as coordination receipt results can be deeply nested.
pub fn clone_value(source: &Value) -> Value {
    let mut result = Value::Null;
    let mut pending = vec![(source, &mut result)];
    while let Some((value, dest)) = pending.pop() {
        match value {
            Value::Array(items) => {
                *dest = Value::Array(vec![Value::Null; items.len()]);
                if let Value::Array(out) = dest {
                    pending.extend(items.iter().zip(out.iter_mut()));
                }
            }
            Value::Object(fields) => {
                *dest = Value::Object(fields.keys().map(|k| (k.clone(), Value::Null)).collect());
                if let Value::Object(out) = dest {
                    pending.extend(fields.values().zip(out.values_mut()));
                }
            }
            _ => *dest = value.clone(),
        }
    }
    result
}
