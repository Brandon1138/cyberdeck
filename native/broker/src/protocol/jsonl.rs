use super::{ClientFrame, RpcError, ServerFrame, validate};
use crate::jsjson::{self, Js};
use bytes::BytesMut;
use memchr::memchr;
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::io;
use tokio_util::codec::Decoder;

#[derive(Default)]
pub struct JsonlDecoder {
    scanned: usize,
    large_buffer: bool,
}

impl JsonlDecoder {
    // Separate framing from parsing so a large complete line can be moved
    // to a blocking worker without copying it or moving the next request.
    pub(crate) fn next_line(&mut self, src: &mut BytesMut) -> Option<BytesMut> {
        const KEEP: usize = 64 * 1024;
        loop {
            let Some(offset) = memchr(b'\n', &src[self.scanned..]) else {
                self.scanned = src.len();
                return None;
            };
            let length = self.scanned + offset;
            self.scanned = 0;
            self.large_buffer |= src.capacity() > KEEP;
            let mut line = src.split_to(length + 1);
            line.truncate(length);
            if self.large_buffer && src.len() <= KEEP {
                *src = BytesMut::from(&src[..]);
                self.large_buffer = false;
            }
            if !line.is_empty() {
                return Some(line);
            }
        }
    }

    pub(crate) fn parse(line: &[u8]) -> Result<ClientFrame, RpcError> {
        // Buffer.toString("utf8") replaces ill-formed sequences inside strings.
        validate::client_frame(&String::from_utf8_lossy(line))
    }
}

impl Decoder for JsonlDecoder {
    type Item = Result<ClientFrame, RpcError>;
    type Error = io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<Self::Item>> {
        Ok(self.next_line(src).map(|line| Self::parse(&line)))
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> io::Result<Option<Self::Item>> {
        let frame = self.decode(src)?;
        if frame.is_none() {
            *src = BytesMut::new();
            *self = Self::default();
        }
        Ok(frame)
    }
}

/// A JSONL frame. Most frames use the ordinary jsjson encoder directly.
pub trait WireFrame: Serialize + Sized {
    fn encode_line(&self) -> serde_json::Result<Vec<u8>> {
        ordinary_line(self)
    }
}

impl WireFrame for ClientFrame {}
impl WireFrame for super::RequestFrame {}
impl WireFrame for RpcError {}
impl WireFrame for Value {}
impl WireFrame for ServerFrame {
    fn encode_line(&self) -> serde_json::Result<Vec<u8>> {
        if let Self::Response {
            id,
            outcome: Ok(result),
        } = self
            && let Value::Array(rows) = result
            && rows.len() >= 32
        {
            let hint = size_hint(result);
            if hint >= 256 * 1024 {
                return array_reply(self, *id, rows, hint);
            }
        }
        ordinary_line(self)
    }
}

pub fn encode_frame(frame: &impl WireFrame) -> serde_json::Result<Vec<u8>> {
    frame.encode_line()
}

fn ordinary_line(frame: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    let mut bytes = jsjson::to_vec(frame)?;
    bytes.push(b'\n');
    Ok(bytes)
}

struct Rows<'a>(&'a [Value]);
impl Serialize for Rows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // A placeholder lets jsjson emit the separator before the batch too.
        // Strip it below, keeping the separator on every batch but the first.
        serializer.collect_seq(std::iter::once(Js(&Value::Null)).chain(self.0.iter().map(Js)))
    }
}

// A reservation hint only. Allow for punctuation, ordinary numbers and a
// little escaping. Escaped text or long numbers can always grow the buffer.
fn size_hint(result: &Value) -> usize {
    let bytes: usize = jsjson::walk(result)
        .map(|v| match v {
            Value::String(s) => s.len() + 2,
            Value::Array(a) => 2 + a.len(),
            Value::Object(o) => 2 + o.keys().map(|k| k.len() + 4).sum::<usize>(),
            Value::Number(_) => 8,
            Value::Null | Value::Bool(_) => 5,
        })
        .sum();
    bytes + bytes / 64
}

// Growing multi-MiB Vecs geometrically retains far more RSS than their
// live size on macOS. Reserve up front and copy one small batch at a time
// into the write buffer. All JSON values still use the jsjson formatter.
fn array_reply(
    frame: &ServerFrame,
    id: u64,
    rows: &[Value],
    hint: usize,
) -> serde_json::Result<Vec<u8>> {
    let envelope = ordinary_line(&ServerFrame::Response {
        id,
        outcome: Ok(Value::Array(Vec::new())),
    })?;
    // Fall back if a future envelope places another field after result.
    let Some(header) = envelope.strip_suffix(b"[]}\n") else {
        return ordinary_line(frame);
    };
    let (prefix, suffix) = envelope.split_at(header.len() + 1);
    let mut out = Vec::with_capacity(envelope.len() + hint);
    out.extend_from_slice(prefix);
    for (i, chunk) in rows.chunks(8).enumerate() {
        let part = jsjson::to_vec(&Rows(chunk))?;
        let start: &[u8] = if i == 0 { b"[null," } else { b"[null" };
        let Some(payload) = part.strip_prefix(start).and_then(|s| s.strip_suffix(b"]")) else {
            return ordinary_line(frame);
        };
        // Leave room for the suffix even with extensive escaping. Avoid
        // doubling a near-complete, multi-MiB response.
        let need = payload.len() + suffix.len();
        if out.capacity() - out.len() < need {
            out.reserve_exact(need.max(out.capacity() / 8));
        }
        out.extend_from_slice(payload);
    }
    out.extend_from_slice(suffix);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batched_replies_match_whole_frame_including_escapes_and_lf() {
        let mut row = jsjson::parse(r#"{"x":"\ud800","7":1e-7,"1":1e20}"#).unwrap();
        row["text"] = "\0\n\\\"🎯".repeat(1100).into();
        for n in [0, 1, 31, 32, 33, 41] {
            let rows = (0..n)
                .map(|index| {
                    let mut r = row.clone();
                    r["index"] = index.into();
                    r
                })
                .collect();
            let frame = ServerFrame::Response {
                id: u64::MAX,
                outcome: Ok(Value::Array(rows)),
            };
            let encoded = encode_frame(&frame).unwrap();
            assert_eq!(encoded, ordinary_line(&frame).unwrap());
            if n == 41 {
                // Node 24 encodeFrame on the same input including the LF.
                use sha2::{Digest, Sha256};
                assert_eq!(
                    hex::encode(Sha256::digest(encoded)),
                    "927cdcc120efed8c097d088b050468065909c977d6f356f697abd9ed8a182bbd"
                );
            }
        }
    }
}
