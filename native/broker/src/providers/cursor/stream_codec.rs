use super::super::{ProviderError, Result};
use crate::jsjson;
use serde_json::{Value, json};

pub enum CursorStreamFrame {
    Json(jsjson::Document),
    Malformed { raw: String, message: String },
}
impl CursorStreamFrame {
    pub fn to_value(&self) -> Value {
        match self {
            Self::Json(v) => {
                let mut frame = json!({"kind":"json"});
                frame["value"] = jsjson::clone_value(v);
                frame
            }
            Self::Malformed { raw, message } => {
                json!({"kind":"malformed","raw":raw,"message":message})
            }
        }
    }
}
pub const MAX_STREAM_BYTES: usize = 16 << 20;
#[derive(Default)]
pub struct CursorStreamDecoder {
    pending: Vec<u8>,
}
impl CursorStreamDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<CursorStreamFrame>> {
        let mut frames = vec![];
        for part in chunk.split_inclusive(|c| *c == b'\n') {
            if self.pending.len() + part.strip_suffix(b"\n").unwrap_or(part).len()
                > MAX_STREAM_BYTES
            {
                return Err(ProviderError::new(
                    "Cursor stream-json frame exceeded the bounded 16777216 byte limit",
                ));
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
    pub fn flush(&mut self) -> Option<CursorStreamFrame> {
        decode(&std::mem::take(&mut self.pending))
    }
}
fn decode(line: &[u8]) -> Option<CursorStreamFrame> {
    let text = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
    if text
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .is_empty()
    {
        return None;
    }
    Some(match jsjson::document(&text) {
        Ok(v) => CursorStreamFrame::Json(v),
        Err(e) => CursorStreamFrame::Malformed {
            message: jsjson::syntax_message(&text, &e),
            raw: text.into_owned(),
        },
    })
}
