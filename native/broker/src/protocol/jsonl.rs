use super::{ClientFrame, RpcError, validate};
use bytes::BytesMut;
use memchr::memchr;
use serde::Serialize;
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

pub fn encode_frame(frame: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    let mut bytes = crate::jsjson::to_vec(frame)?;
    bytes.push(b'\n');
    Ok(bytes)
}
