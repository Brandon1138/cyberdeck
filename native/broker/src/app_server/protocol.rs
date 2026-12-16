use crate::jsjson::{self, Document};
use serde_json::Value;

#[derive(Debug, thiserror::Error, Clone)]
#[error("{message}")]
pub struct Error {
    pub code: &'static str,
    pub message: String,
}
impl Error {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub(super) fn plain(message: impl Into<String>) -> Self {
        Self::new("", message)
    }
    pub(super) fn mismatch(message: impl Into<String>) -> Self {
        Self::new("PROTOCOL_MISMATCH", message)
    }
    pub(super) fn process(message: impl std::fmt::Display) -> Self {
        Self::new(
            "DISCONNECTED",
            format!("App Server process error: {message}"),
        )
    }
}
pub type Result<T> = std::result::Result<T, Error>;
pub(super) fn positive(name: &str, value: u64) -> Result<()> {
    if value == 0 || value > jsjson::MAX_SAFE_INTEGER {
        return Err(Error::plain(format!(
            "{name} must be a positive safe integer"
        )));
    }
    Ok(())
}
pub struct AppServerJsonDecoder {
    pending: Vec<u8>,
    max: usize,
}
pub const DEFAULT_FRAME_BYTES: usize = 256 * 1024;
impl Default for AppServerJsonDecoder {
    fn default() -> Self {
        Self {
            pending: vec![],
            max: DEFAULT_FRAME_BYTES,
        }
    }
}
impl AppServerJsonDecoder {
    pub fn new(max: usize) -> Result<Self> {
        positive("maxFrameBytes", max as u64)?;
        Ok(Self {
            max,
            pending: vec![],
        })
    }
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Document>> {
        let mut frames = vec![];
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            let body = part.strip_suffix(b"\n");
            let bytes = body.unwrap_or(part);
            if self.pending.len() + bytes.len() > self.max {
                return Err(Error::new(
                    "FRAME_TOO_LARGE",
                    format!(
                        "App Server frame exceeded the bounded {}-byte limit",
                        self.max
                    ),
                ));
            }
            self.pending.extend_from_slice(bytes);
            if body.is_none() {
                continue;
            }
            let raw = String::from_utf8_lossy(&self.pending);
            let line = raw.strip_suffix('\r').unwrap_or(&raw);
            if !trim(line).is_empty() {
                let frame = jsjson::document(line).map_err(|e| {
                    Error::new(
                        "MALFORMED_FRAME",
                        format!(
                            "Malformed App Server JSON-RPC frame: {}",
                            jsjson::syntax_message(line, &e)
                        ),
                    )
                })?;
                if !frame.is_object() {
                    return Err(Error::new(
                        "MALFORMED_FRAME",
                        "Malformed App Server frame: expected object",
                    ));
                }
                if frame.get("jsonrpc").is_some_and(|v| v != "2.0") {
                    return Err(Error::mismatch(
                        "App Server frame declared an incompatible JSON-RPC version",
                    ));
                }
                frames.push(frame)
            }
            self.pending.clear()
        }
        Ok(frames)
    }
    pub fn flush(&mut self) -> Result<()> {
        let bytes = self.pending.len();
        if bytes == 0 {
            return Ok(());
        }
        self.pending.clear();
        Err(Error::new(
            "MALFORMED_FRAME",
            format!("App Server disconnected with a partial {bytes}-byte frame"),
        ))
    }
}
pub(super) fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}
pub fn require_object<'a>(v: &'a Value, label: &str) -> Result<&'a Value> {
    if v.is_object() {
        Ok(v)
    } else {
        Err(Error::mismatch(format!("{label} must be an object")))
    }
}
pub fn require_string<'a>(v: &'a Value, label: &str) -> Result<&'a str> {
    v.as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::mismatch(format!("{label} must be a non-empty string")))
}
pub(super) fn string(v: Option<&Value>) -> String {
    let Some(value) = v else {
        return "undefined".into();
    };
    let mut out = String::new();
    let mut stack = vec![Some(value)];
    while let Some(item) = stack.pop() {
        match item {
            None => out.push(','),
            Some(Value::Array(items)) => {
                for (i, part) in items.iter().enumerate().rev() {
                    stack.push(Some(part));
                    if i > 0 {
                        stack.push(None)
                    }
                }
            }
            Some(Value::Object(_)) => out.push_str("[object Object]"),
            Some(Value::String(s)) => out.push_str(s),
            Some(Value::Null) if !value.is_null() => {}
            Some(v) => out.push_str(&jsjson::stringify(v).unwrap_or_default()),
        }
    }
    out
}
