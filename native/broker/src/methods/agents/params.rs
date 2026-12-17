//! Zod input subset used by the R3b methods. Use B2's ordered input schemas for
//! field order, defaults and bounds. Refinements and diagnostics live here.
use super::*;
use crate::jsjson;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;
use uuid::{Uuid, Variant};

static SCHEMAS: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
    let contract = jsjson::parse(include_str!(
        "../../../../../docs/architecture/rust-port/methods.json"
    ))
    .expect("B2 method contract must parse");
    contract["methods"]
        .as_array()
        .expect("B2 methods")
        .iter()
        .filter(|e| {
            matches!(
                e["name"].as_str(),
                Some(
                    "agent.thread.enqueue"
                        | "agent.notifications.configure"
                        | "agent.notifications.notice"
                        | "agent.attention.arm"
                        | "agent.attention.cancel"
                        | "agent.worker.wait"
                        | "fleet.instruction.withdraw"
                )
            ) || super::live::METHODS.contains(&e["name"].as_str().unwrap_or_default())
                || e["phase"] == 1
                    && ["agent.", "job.", "strigoi."]
                        .iter()
                        .any(|prefix| e["name"].as_str().is_some_and(|s| s.starts_with(prefix)))
        })
        .map(|e| {
            (
                e["name"].as_str().expect("B2 name").to_owned(),
                e["params"].clone(),
            )
        })
        .collect()
});

pub(super) fn parse(method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
    let result = parse_writable(method, raw)?;
    if [
        "attentionEpoch",
        "attentionReceiptId",
        "acknowledgeThrough",
        "acknowledgeHandoffIds",
    ]
    .iter()
    .any(|key| result.get(key).is_some())
    {
        return Err(RpcError::new(
            "METHOD_NOT_FOUND",
            format!("{method} acknowledgement is not implemented in rust broker"),
        ));
    }
    Ok(result)
}

pub(crate) fn parse_writable(method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
    let Some(schema) = SCHEMAS
        .get(method)
        .filter(|s| s["type"] == "object" || s["anyOf"].is_array())
    else {
        return Ok(Value::Null);
    };
    let input = raw.decode()?;
    let mut issues = Vec::new();
    let result = validate(schema, Some(&input), &mut Vec::new(), &mut issues);
    if method == "agent.worker.control" {
        super::validator::control(&result, &mut issues)
    }
    let epoch = result.get("attentionEpoch").is_some();
    let receipt = result.get("attentionReceiptId").is_some();
    let ack = result.get("acknowledgeThrough").is_some();
    if method == "agent.notifications.read"
        && (receipt && !epoch || epoch && ack)
        && !issues
            .iter()
            .any(|i| matches!(i["code"].as_str(), Some("invalid_type" | "invalid_value")))
    {
        issues.push(json!({"code":"custom","path":[],"message":"Attention reads use an epoch and receipt ID for acknowledgement, never acknowledgeThrough"}));
    }
    if !issues.is_empty() {
        return Err(crate::methods::invalid(&issues));
    }
    Ok(result)
}

fn kind(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

pub(super) fn validate(
    schema: &Value,
    input: Option<&Value>,
    path: &mut Vec<Value>,
    issues: &mut Vec<Value>,
) -> Value {
    let value = input.unwrap_or(&Value::Null);
    if let Some(result) = super::validator::special(schema, input, path, issues) {
        return result;
    }
    if let Some(options) = schema["enum"].as_array() {
        if !options.contains(value) {
            let choices = options
                .iter()
                .map(|v| jsjson::stringify(v).expect("enum literal"))
                .collect::<Vec<_>>()
                .join("|");
            issues.push(json!({"code":"invalid_value","values":options,"path":path,"message":format!("Invalid option: expected one of {choices}")}));
            return Value::Null;
        }
        return value.clone();
    }
    let ty = schema["type"].as_str().unwrap_or_default();
    let expected = if ty == "integer" { "number" } else { ty };
    let received = kind(input);
    if expected != received {
        issues.push(json!({"expected":expected,"code":"invalid_type","path":path,"message":format!("Invalid input: expected {expected}, received {received}")}));
        return Value::Null;
    }
    match value {
        Value::Object(map) => {
            let mut out = json!({});
            let Some(fields) = schema["properties"].as_object() else {
                return out;
            };
            for (key, field) in fields {
                if !map.contains_key(key)
                    && !schema["required"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|k| k == key))
                {
                    if let Some(default) = field.get("default") {
                        out[key] = default.clone()
                    }
                    continue;
                }
                path.push(json!(key));
                out[key] = validate(field, map.get(key), path, issues);
                path.pop();
            }
            if schema["additionalProperties"] == false {
                let extras: Vec<_> = map.keys().filter(|k| !fields.contains_key(*k)).collect();
                if !extras.is_empty() {
                    let plural = if extras.len() == 1 { "" } else { "s" };
                    let keys = extras
                        .iter()
                        .map(|k| format!("\"{k}\""))
                        .collect::<Vec<_>>()
                        .join(", ");
                    issues.push(json!({"code":"unrecognized_keys","keys":extras,"path":path,"message":format!("Unrecognized key{plural}: {keys}")}));
                }
            }
            if path.last().is_some_and(|k| k == "workspace")
                && let Some(kind) = out["provisioning"].as_str()
                && kind != "cyberdeck-provisioned"
                && out.get("worktreePath").is_none()
            {
                path.push("worktreePath".into());
                issues.push(json!({"code":"custom","path":path,"message":format!("worktreePath is required for provisioning {kind}")}));
                path.pop();
            }
            return out;
        }
        Value::Array(items) => {
            let start = issues.len();
            let mut checked = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                path.push(json!(i));
                checked.push(validate(&schema["items"], Some(item), path, issues));
                path.pop();
            }
            bounds(schema, items.len() as i64, "array", path, issues);
            if schema["x-refinement"] == true
                && path.as_slice() == [json!("targets")]
                && !issues[start..].iter().any(|issue| {
                    matches!(
                        issue["code"].as_str(),
                        Some("invalid_type" | "unrecognized_keys" | "invalid_value")
                    )
                })
            {
                let mut seen = std::collections::HashSet::new();
                if checked
                    .iter()
                    .any(|v| !seen.insert(v["sessionId"].as_str()))
                {
                    issues.push(json!({"code":"custom","path":path,"message":"Each worker may appear only once in a wait"}));
                }
            }
            return Value::Array(checked);
        }
        Value::String(s) => {
            let s = if schema["x-normalize"] == "trim" {
                s.trim_matches(|c: char| c == '\u{feff}' || c.is_whitespace() && c != '\u{85}')
            } else {
                s
            };
            if let Some(pattern) = schema["pattern"].as_str() {
                if pattern == "^[a-z][a-z0-9-]*$" {
                    if !s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                        || !s
                            .bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                    {
                        issues.push(json!({"origin":"string","code":"invalid_format","format":"regex","pattern":format!("/{pattern}/"),"path":path,"message":"provider id must be a lowercase slug"}));
                    }
                } else if schema["format"] == "uuid" {
                    let valid = s.len() == 36
                        && Uuid::parse_str(s).is_ok_and(|id| {
                            id.is_nil()
                                || s == "ffffffff-ffff-ffff-ffff-ffffffffffff"
                                || (id.get_variant() == Variant::RFC4122
                                    && (1..=8).contains(&id.get_version_num()))
                        });
                    if !valid {
                        issues.push(json!({"origin":"string","code":"invalid_format","format":"uuid","pattern":format!("/{pattern}/"),"path":path,"message":"Invalid UUID"}))
                    }
                } else if schema["format"] == "date-time" {
                    if !crate::store::attention::timestamp(s) {
                        issues.push(json!({"origin":"string","code":"invalid_format","format":"datetime","pattern":format!("/{pattern}/"),"path":path,"message":"Invalid ISO datetime"}));
                    }
                } else if schema["format"] == "starts_with" {
                    if !s.starts_with('/') {
                        issues.push(json!({"origin":"string","code":"invalid_format","format":"starts_with","prefix":"/","path":path,"message":"Invalid string: must start with \"/\""}));
                    }
                } else if s.len() != 64
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    let regex = if path.last().is_some_and(|v| v == "sha256") {
                        format!("/{pattern}/")
                    } else {
                        format!("/{pattern}/u")
                    };
                    issues.push(json!({"origin":"string","code":"invalid_format","format":"regex","pattern":regex,"path":path,"message":format!("Invalid string: must match pattern {regex}")}));
                }
            }
            bounds(schema, jsjson::utf16_len(s) as i64, "string", path, issues);
            return json!(s);
        }
        Value::Number(n) => {
            let n = n.as_f64().unwrap_or_default();
            if n.fract() != 0.0 {
                issues.push(json!({"expected":"int","format":"safeint","code":"invalid_type","path":path,"message":"Invalid input: expected int, received number"}));
            } else {
                bounds(schema, n as i64, "number", path, issues);
                return json!(n as i64);
            }
        }
        _ => {}
    }
    value.clone()
}

fn bounds(schema: &Value, n: i64, origin: &str, path: &[Value], issues: &mut Vec<Value>) {
    const SAFE: i64 = jsjson::MAX_SAFE_INTEGER as i64;
    if origin == "number" && !(-SAFE..=SAFE).contains(&n) {
        let (code, key, limit, msg) = if n > 0 {
            (
                "too_big",
                "maximum",
                SAFE,
                "Too big: expected int to be <=9007199254740991",
            )
        } else {
            (
                "too_small",
                "minimum",
                -SAFE,
                "Too small: expected int to be >=-9007199254740991",
            )
        };
        issues.push(json!({"code":code,(key):limit,"note":"Integers must be within the safe integer range.","origin":"int","inclusive":true,"path":path,"message":msg}));
    }
    let (min, max, verb, suffix) = match origin {
        "string" => ("minLength", "maxLength", "have", " characters"),
        "array" => ("minItems", "maxItems", "have", " items"),
        _ => ("minimum", "maximum", "be", ""),
    };
    let greater = schema["exclusiveMinimum"].as_i64();
    let inclusive = greater.is_none();
    if let Some(bound) = greater.or_else(|| schema[min].as_i64())
        && (n < bound || (!inclusive && n == bound))
    {
        let op = if inclusive { ">=" } else { ">" };
        issues.push(json!({"origin":origin,"code":"too_small","minimum":bound,"inclusive":inclusive,"path":path,"message":format!("Too small: expected {origin} to {verb} {op}{bound}{suffix}")}));
    }
    if let Some(bound) = schema[max].as_i64()
        && bound != SAFE
        && n > bound
    {
        issues.push(json!({"origin":origin,"code":"too_big","maximum":bound,"inclusive":true,"path":path,"message":format!("Too big: expected {origin} to {verb} <={bound}{suffix}")}));
    }
}
