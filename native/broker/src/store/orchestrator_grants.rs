//! Domain rules shared by activation, legacy journal replay and grant toggles.
use super::{Result, StoreError, string, wire};
use serde_json::{Value, json};

pub const ORCHESTRATOR_GRANT_CAPABILITIES: &[&str] = &[
    "thread.list",
    "thread.read",
    "thread.enqueue",
    "worker.start",
    "orchestrator.inspect",
    "orchestrator.stop",
    "orchestrator.create",
    "workflow.run",
];

/// MIK-257: the only place a peer's grant may be narrowed.
pub fn peer_grant_capabilities(creator: &[Value]) -> Vec<Value> {
    creator.to_vec()
}

/// Fleet-created bindings (including manual peers and the resident) have
/// no creator grant. Agent-created peers must pass their creator's current list.
pub fn launch_grant(id: &str, scope: &Value, creator: Option<&[Value]>) -> Value {
    let capabilities = match creator {
        Some(caps) => Value::Array(peer_grant_capabilities(caps)),
        None => json!(ORCHESTRATOR_GRANT_CAPABILITIES),
    };
    json!({"subjectSessionId":id,"capabilities":capabilities,"scope":scope})
}

pub fn orchestrator_key(kind: &str, cwd: &str) -> String {
    if kind == "fleet" {
        "fleet".to_owned()
    } else {
        format!("workspace:{cwd}")
    }
}

pub fn peer_orchestrator_key(primary: &str, session_id: &str) -> String {
    format!("{primary}:peer:{session_id}")
}

pub(super) fn parse_binding(raw: &Value) -> Result<Value> {
    let mut row = parse_with_lineage("binding", raw).map_err(|_| {
        StoreError::diagnostic(
            "STORE_CORRUPT",
            wire::diagnostics("binding", raw, false),
            None,
        )
    })?;
    let key = string(&row, "key")?;
    let peer = key.ends_with(&format!(":peer:{}", string(&row, "sessionId")?));
    if row.get("kind").is_none() {
        // Transform after schema stripping: legacy kind is inserted last.
        row["kind"] = if peer { "peer" } else { "primary" }.into();
    }
    let resident = row["kind"] == "resident";
    let reserved = row["key"] == "resident:strigoi";
    let mut issues = Vec::new();
    let mut issue =
        |message: &str| issues.push(json!({"code":"custom","path":[],"message":message}));
    if row["kind"] == "peer" && !peer {
        issue("A peer binding's key must end with its :peer:<sessionId> suffix");
    }
    if resident
        && (!reserved
            || row["scope"]["kind"] != "fleet"
            || row.get("resident").is_none()
            || row["grant"]["subjectSessionId"] != row["sessionId"]
            || row["grant"]["scope"]["kind"] != "fleet")
    {
        issue("A resident binding must identify Strigoi and its fleet grant");
    }
    if !resident && row.get("resident").is_some() {
        issue("Resident metadata belongs only to resident bindings");
    }
    if reserved && !resident {
        issue("The Strigoi key is reserved for the resident binding");
    }
    if !issues.is_empty() {
        return Err(StoreError::diagnostic(
            "STORE_CORRUPT",
            crate::jsjson::pretty(&issues)?,
            None,
        ));
    }
    Ok(row)
}

// The generated shared validator measures maxLength in UTF-16 units. This
// checkout's Zod counts code points. On overflow retry only these two bounded
// strings with a BMP representative per code point, restoring the original
// text before projection, hashing or persistence. Whitespace is unchanged.
pub(super) fn parse_with_lineage(schema: &str, raw: &Value) -> Result<Value> {
    let error = match wire::parse(schema, raw) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let paths = if schema == "binding" {
        [
            ("/createdBy/mutationId", 200),
            ("/createdBy/approval/quote", 500),
        ]
    } else {
        [
            ("/state/activeBinding/createdBy/mutationId", 200),
            ("/state/activeBinding/createdBy/approval/quote", 500),
        ]
    };
    let mut adjusted = None;
    let mut restore = vec![];
    for (path, max) in paths {
        let Some(s) = raw.pointer(path).and_then(Value::as_str) else {
            continue;
        };
        if crate::jsjson::utf16_len(s) <= max
            || char::decode_utf16(crate::jsjson::utf16_units(s)).count() > max
        {
            continue;
        }
        let doc = adjusted
            .get_or_insert_with(|| crate::jsjson::Document(crate::jsjson::clone_value(raw)));
        let field = doc.pointer_mut(path).expect("path exists in clone");
        restore.push((path, field.take()));
        *field = Value::String(
            s.chars()
                .map(|c| if c.len_utf16() == 2 { 'x' } else { c })
                .collect(),
        );
    }
    let Some(doc) = adjusted else {
        return Err(error);
    };
    let mut row = wire::parse(schema, &doc)?;
    for (path, value) in restore {
        *row.pointer_mut(path).ok_or_else(super::corrupt)? = value;
    }
    Ok(row)
}
