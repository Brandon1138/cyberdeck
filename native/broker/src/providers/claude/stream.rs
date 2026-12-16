//! Schema-free newline framing. Keep incomplete UTF-8 bytes between pushes.
//! The caller fails the run closed on overflow, never interprets a prefix.
use super::super::{Result, trim};
use crate::{
    jsjson::{self, Document},
    store::StoreError,
};
use serde_json::json;

pub const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_FRAMES: usize = 65536;

#[derive(Default)]
pub struct ClaudeStreamDecoder {
    pending: Vec<u8>,
}
impl ClaudeStreamDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Document>> {
        let mut frames = vec![];
        for part in chunk.split_inclusive(|&b| b == b'\n') {
            if self.pending.len() + part.len() > MAX_STREAM_BYTES || frames.len() >= MAX_FRAMES {
                return Err(StoreError::Invalid("Claude stream exceeds capture limit"));
            }
            if let Some(line) = part.strip_suffix(b"\n") {
                self.pending.extend_from_slice(line);
                if let Some(frame) = decode(&self.pending) {
                    frames.push(frame);
                }
                self.pending.clear();
            } else {
                self.pending.extend_from_slice(part);
            }
        }
        Ok(frames)
    }
    pub fn flush(&mut self) -> Option<Document> {
        decode(&std::mem::take(&mut self.pending))
    }
}
fn decode(line: &[u8]) -> Option<Document> {
    let raw = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
    if trim(&raw).is_empty() {
        return None;
    }
    Some(match jsjson::document(&raw) {
        Ok(value) => {
            let mut frame = Document(json!({"kind":"json"}));
            frame["value"] = value.into_value();
            frame
        }
        Err(e) => Document(
            json!({"kind":"malformed","raw":jsjson::from_utf16(raw.encode_utf16()),"message":jsjson::syntax_message(&raw,&e)}),
        ),
    })
}
