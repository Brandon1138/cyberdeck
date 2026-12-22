//! Only the broker's authorized workspace callback may call trust(). The
//! exact real path is the key. Neither a parent nor a future tool is trusted.
use super::super::{
    Result, error,
    files::{read_text, replace_unsynced},
};
use crate::{
    jsjson::{self, Document},
    store::{StoreError, files::optional},
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct ClaudeWorkspaceTrust {
    pub settings_path: PathBuf,
    tail: Mutex<()>,
}
impl ClaudeWorkspaceTrust {
    pub fn new(settings_path: PathBuf) -> Self {
        Self {
            settings_path,
            tail: Mutex::new(()),
        }
    }

    pub fn trust(&self, cwd: &str) -> Result<String> {
        self.trust_with(cwd, |path| {
            Ok(std::fs::canonicalize(path)?.to_string_lossy().into_owned())
        })
    }

    pub fn trust_with(
        &self,
        cwd: &str,
        canonicalize: impl FnOnce(&str) -> Result<String>,
    ) -> Result<String> {
        self.trust_guarded(cwd, canonicalize, |_| Ok(true))
    }

    pub(crate) fn trust_guarded(
        &self,
        cwd: &str,
        canonicalize: impl FnOnce(&str) -> Result<String>,
        authorize: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<String> {
        // Keep read -> plan -> rename indivisible across launches. Never
        // hand the runtime a stale snapshot to apply after releasing tail.
        let _guard = self.tail.lock();
        let canonical = canonicalize(cwd)?;
        let source = optional(read_text(&self.settings_path))?;
        if let Some(body) = trust_seed(&self.settings_path, source.as_deref(), &canonical)? {
            if !authorize(&canonical)? {
                return Ok(canonical);
            }
            if optional(read_text(&self.settings_path))? != source {
                return Err(error(
                    "CLAUDE_TRUST_CONFIG_CHANGED",
                    "Claude settings changed during trust authorization",
                ));
            }
            replace_unsynced(&self.settings_path, &body, false)?;
        }
        Ok(canonical)
    }
}

pub fn trust_seed(path: &Path, source: Option<&str>, canonical: &str) -> Result<Option<String>> {
    let invalid = || {
        error(
            "CLAUDE_TRUST_CONFIG_INVALID",
            format!(
                "Claude workspace trust config is invalid at {}",
                path.display()
            ),
        )
    };
    let mut settings = jsjson::document(source.unwrap_or("{}")).map_err(|_| invalid())?;
    if !settings.is_object() || settings.get("projects").is_some_and(|v| !v.is_object()) {
        return Err(invalid());
    }
    if settings["projects"][canonical]["hasTrustDialogAccepted"] == true {
        return Ok(None);
    }
    let entry = &mut settings["projects"][canonical];
    // Object spread keeps own enumerable keys even when a legacy entry
    // isn't a record. In particular strings are indexed by UTF-16 units.
    if !entry.is_object() {
        let mut fields = Document(json!({}));
        match entry.take() {
            Value::String(text) => {
                for (i, unit) in jsjson::utf16_units(&text).enumerate() {
                    fields[i.to_string()] = jsjson::from_utf16([unit]).into();
                }
            }
            Value::Array(values) => {
                for (i, value) in values.into_iter().enumerate() {
                    fields[i.to_string()] = value;
                }
            }
            _ => {}
        }
        *entry = fields.into_value();
    }
    jsjson::discard(std::mem::replace(
        &mut entry["hasTrustDialogAccepted"],
        true.into(),
    ));
    Ok(Some(indent(&jsjson::stringify(&settings)?)?))
}

// JSON.stringify(value, null, 2). Expand only structural punctuation in
// jsjson output, retaining JS ordering, number spelling and lone surrogates.
fn indent(compact: &str) -> Result<String> {
    let mut out = String::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    let bytes = compact.as_bytes();
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', 2 * depth));
    };
    for (i, c) in compact.char_indices() {
        if out.len() >= 16 * 1024 * 1024 {
            return Err(StoreError::Invalid("Provider settings exceed 16 MiB"));
        }
        if quoted {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            }
            continue;
        }
        match c {
            '"' => {
                quoted = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                if !matches!(bytes[i + 1], b'}' | b']') {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                if !matches!(bytes[i - 1], b'{' | b'[') {
                    depth -= 1;
                    newline(&mut out, depth);
                }
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            _ => out.push(c),
        }
    }
    out.push('\n');
    Ok(out)
}
