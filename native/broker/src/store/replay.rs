//! Log-specific validation order and diagnostics. Lease checks nested
//! versions after unknown fields are stripped. The other logs check raw JSON.
use super::{Result, StoreError, seen_ids::SeenIds, string, wire};
use crate::jsjson;
use serde_json::Value;
use std::path::Path;

pub(super) enum Log<'a> {
    Lease,
    Coordination(&'a Path),
    Notification,
}

pub(super) fn syntax(line: &str, error: &serde_json::Error) -> String {
    // Use the same scanner that the protocol uses for V8 error positions.
    match jsjson::raw::<&serde_json::value::RawValue>(line) {
        Ok(_) => jsjson::syntax_message(line, error),
        Err(raw) => jsjson::syntax_message(line, &raw),
    }
}

impl Log<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::Lease => "lease",
            Self::Coordination(_) => "worker coordination",
            Self::Notification => "notification",
        }
    }

    fn location(&self, n: Option<usize>) -> String {
        let path = match self {
            Self::Coordination(path) => format!(" in {}", path.display()),
            _ => String::new(),
        };
        match n {
            Some(line) => format!("{path} at line {line}"),
            None => path,
        }
    }

    fn version(&self, value: &Value, n: Option<usize>) -> Result<()> {
        if let Some(version) = value["schemaVersion"].as_f64().filter(|v| *v != 1.0) {
            let name = self.name();
            let at = self.location(n);
            let version = jsjson::stringify(&Value::from(version))?;
            return Err(StoreError::diagnostic(
                "SCHEMA_VERSION_UNSUPPORTED",
                format!("Unsupported {name} schema version {version}{at}"),
                n,
            ));
        }
        Ok(())
    }

    pub(super) fn versions(&self, value: &Value, n: Option<usize>) -> Result<()> {
        for node in jsjson::walk(value).filter(|n| n.is_object()) {
            self.version(node, n)?;
        }
        Ok(())
    }

    pub(super) fn record(&self, line: &str, n: usize, seen: &mut SeenIds) -> Result<Value> {
        let name = self.name();
        let loc = || self.location(Some(n));
        let corrupt = |message| StoreError::diagnostic("STORE_CORRUPT", message, Some(n));
        if wire::trim(line).is_empty() {
            return Err(corrupt(format!("Blank {name} record{}", loc())));
        }
        let raw = jsjson::document(line).map_err(|error| {
            let mut message = format!("Invalid {name} JSON{}", loc());
            if !matches!(self, Self::Notification) {
                message.push_str(": ");
                message.push_str(&syntax(line, &error));
            }
            corrupt(message)
        })?;
        let (schema, key) = match self {
            Self::Lease => ("lease", "eventId"),
            Self::Coordination(_) => ("coordination", "transactionId"),
            Self::Notification => ("notification", "recordId"),
        };
        if matches!(self, Self::Lease) {
            self.version(&raw, Some(n))?;
        } else {
            self.versions(&raw, Some(n))?;
        }
        let row = jsjson::Document(wire::parse(schema, &raw).map_err(|_| {
            let mut message = format!("Invalid {name} record{}", loc());
            if !matches!(self, Self::Notification) {
                message.push_str(": ");
                message.push_str(&wire::diagnostics(schema, &raw, true));
            }
            corrupt(message)
        })?);
        if matches!(self, Self::Lease) {
            self.versions(&row, Some(n))?;
        }
        let id = string(&row, key)?;
        if !seen.insert(id)? {
            let (code, message) = match self {
                Self::Lease => ("DUPLICATE_EVENT_ID", format!("Duplicate lease event {id}")),
                Self::Coordination(_) => (
                    "DUPLICATE_TRANSACTION_ID",
                    format!("Duplicate worker coordination transaction {id}"),
                ),
                Self::Notification => (
                    "DUPLICATE_RECORD_ID",
                    "Duplicate notification record ID".to_owned(),
                ),
            };
            return Err(StoreError::diagnostic(code, message + &loc(), Some(n)));
        }
        Ok(row.into_value())
    }
}
