use super::super::{ProviderError, Result};
use crate::jsjson;

pub const DEFAULT_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;
pub struct AntigravityTextCollector {
    max_bytes: usize,
    bytes: Vec<u8>,
    seen: usize,
}
impl AntigravityTextCollector {
    pub fn new(limit: Option<usize>) -> Result<Self> {
        let max_bytes = limit.unwrap_or(DEFAULT_OUTPUT_LIMIT_BYTES);
        if max_bytes == 0 || max_bytes as u64 > jsjson::MAX_SAFE_INTEGER {
            return Err(ProviderError::new(
                "maxBytes must be a positive safe integer",
            ));
        }
        Ok(Self {
            max_bytes,
            bytes: vec![],
            seen: 0,
        })
    }
    pub fn push(&mut self, chunk: &[u8]) -> Result<()> {
        self.seen = self.seen.saturating_add(chunk.len());
        if self.seen > self.max_bytes {
            return Err(ProviderError::new(format!(
                "Antigravity output exceeded the bounded {} byte limit",
                self.max_bytes
            )));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(())
    }
    pub fn text(&self) -> Result<&str> {
        let text = std::str::from_utf8(&self.bytes).map_err(|_| malformed())?;
        Ok(text.strip_prefix('\u{feff}').unwrap_or(text))
    }
}
fn malformed() -> ProviderError {
    ProviderError::new(
        "Antigravity emitted malformed UTF-8 output: The encoded data was not valid for encoding utf-8",
    )
}
pub(super) fn decode(bytes: Vec<u8>) -> Result<String> {
    let mut text = String::from_utf8(bytes).map_err(|_| malformed())?;
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    Ok(text)
}
