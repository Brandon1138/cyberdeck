use super::{ClientFrame, RpcError, validate};
use bytes::BytesMut;
use memchr::memchr;
use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};
use std::io::{self, Write};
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
        writer.write_all(ryu_js::Buffer::new().format_finite(value).as_bytes())
    }

    fn write_f32<W: ?Sized + Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        self.write_f64(writer, f64::from(value))
    }
}
