use super::{ClientFrame, RpcError, syntax, validate};
use bytes::{Buf, BytesMut};
use memchr::memchr;
use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};
use std::io::{self, Write};
use tokio_util::codec::Decoder;

// TS has no explicit limit. Bound unterminated input while leaving room for a
// base64-encoded 20 MiB payload. Never interpret a tail of a rejected line as a request.
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub struct JsonlDecoder {
    scanned: usize,
    discarding: bool,
    large_buffer: bool,
}

impl JsonlDecoder {
    fn consume(&mut self, src: &mut BytesMut, count: usize) {
        // advance() slides a window over the same allocation. Once the tail
        // is small, free the large backing store, including on an error path.
        const KEEP: usize = 64 * 1024;
        self.large_buffer |= src.capacity() > KEEP;
        if !self.large_buffer && count == src.len() {
            src.clear();
            return;
        }
        src.advance(count);
        if self.large_buffer && src.len() <= KEEP {
            let mut tail = BytesMut::with_capacity(src.len().max(8192));
            tail.extend_from_slice(src);
            *src = tail;
            self.large_buffer = false;
        }
    }
}

impl Decoder for JsonlDecoder {
    type Item = Result<ClientFrame, RpcError>;
    type Error = io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<Self::Item>> {
        loop {
            let Some(offset) = memchr(b'\n', &src[self.scanned..]) else {
                if self.discarding || src.len() > MAX_FRAME_BYTES {
                    self.discarding = true;
                    self.scanned = 0;
                    self.consume(src, src.len());
                } else {
                    self.scanned = src.len();
                }
                return Ok(None);
            };
            let length = self.scanned + offset;
            self.scanned = 0;
            if std::mem::take(&mut self.discarding) || length > MAX_FRAME_BYTES {
                self.consume(src, length + 1);
                return Ok(Some(Err(RpcError::invalid_frame(format!(
                    "JSONL frame exceeds {MAX_FRAME_BYTES} bytes"
                )))));
            }
            if length == 0 {
                self.consume(src, 1);
                continue;
            }

            // Buffer.toString("utf8") replaces ill-formed sequences, including inside strings.
            let line = String::from_utf8_lossy(&src[..length]);
            let frame = serde_json::from_str(&line)
                .map_err(|error| RpcError::invalid_frame(syntax::message(&line, &error)))
                .and_then(validate::client_frame);
            self.consume(src, length + 1);
            return Ok(Some(frame));
        }
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> io::Result<Option<Self::Item>> {
        let frame = self.decode(src)?;
        if frame.is_none() {
            src.clear();
            *self = Self::default();
        }
        Ok(frame)
    }
}

pub fn encode_frame(frame: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    frame.serialize(&mut Serializer::with_formatter(&mut bytes, JsonNumbers))?;
    bytes.push(b'\n');
    Ok(bytes)
}

// JSON.stringify emits integral doubles without ".0", and switches to exponent
// notation outside [1e-6, 1e21). This matters for nested params, telemetry and results.
struct JsonNumbers;

impl Formatter for JsonNumbers {
    fn write_u64<W: ?Sized + Write>(&mut self, writer: &mut W, value: u64) -> io::Result<()> {
        if value > 9_007_199_254_740_991 {
            self.write_f64(writer, value as f64)
        } else {
            serde_json::ser::CompactFormatter.write_u64(writer, value)
        }
    }

    fn write_i64<W: ?Sized + Write>(&mut self, writer: &mut W, value: i64) -> io::Result<()> {
        if value.unsigned_abs() > 9_007_199_254_740_991 {
            self.write_f64(writer, value as f64)
        } else {
            serde_json::ser::CompactFormatter.write_i64(writer, value)
        }
    }

    fn write_f64<W: ?Sized + Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        if value == 0.0 {
            writer.write_all(b"0")
        } else if value.abs() >= 1e21 {
            writer.write_all(format!("{value:e}").replace('e', "e+").as_bytes())
        } else if value.abs() < 1e-6 {
            write!(writer, "{value:e}")
        } else {
            write!(writer, "{value}")
        }
    }
}
