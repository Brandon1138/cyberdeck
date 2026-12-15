//! Zod input subset used by the R3b methods. Use B2's ordered input schemas for
//! field order, defaults and bounds. Refinements and diagnostics live here.
use super::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;
use uuid::{Uuid, Variant};

#[derive(Deserialize)]
struct Catalog {
    methods: Vec<Entry>,
}
#[derive(Deserialize)]
struct Entry {
    name: String,
    phase: u8,
    params: Value,
}

static SCHEMAS: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
    let contract: Catalog = serde_json::from_str(include_str!(
        "../../../../../docs/architecture/rust-port/methods.json"
    ))
    .expect("B2 method contract must parse");
    contract
        .methods
        .into_iter()
        .filter(|e| {
            e.phase == 1
                && ["agent.", "job.", "strigoi."]
                    .iter()
                    .any(|prefix| e.name.starts_with(prefix))
        })
        .map(|e| (e.name, e.params))
        .collect()
});

pub(super) fn parse(method: &str, raw: &(impl Serialize + ?Sized)) -> MethodResult {
    let Some(schema) = SCHEMAS.get(method).filter(|s| s["type"] == "object") else {
        return Ok(Value::Null);
    };
    let input =
        serde_json::to_value(raw).map_err(|e| RpcError::new("INVALID_REQUEST", e.to_string()))?;
    let mut issues = Vec::new();
    let result = validate(schema, Some(&input), &mut Vec::new(), &mut issues);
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
        return Err(RpcError::new(
            "INVALID_REQUEST",
            serde_json::to_string_pretty(&issues).unwrap_or_default(),
        ));
    }
    if epoch || receipt || ack || result.get("acknowledgeHandoffIds").is_some() {
        return Err(RpcError::new(
            "METHOD_NOT_FOUND",
            format!("{method} acknowledgement is not implemented in rust broker"),
        ));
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

fn validate(
    schema: &Value,
    input: Option<&Value>,
    path: &mut Vec<Value>,
    issues: &mut Vec<Value>,
) -> Value {
    let value = input.unwrap_or(&Value::Null);
    if let Some(options) = schema["enum"].as_array() {
        if !options.contains(value) {
            let choices = options
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("|");
            issues.push(json!({"code":"invalid_value","values":options,"path":path,"message":format!("Invalid option: expected one of {choices}")}));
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
            return out;
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                path.push(json!(i));
                validate(&schema["items"], Some(item), path, issues);
                path.pop();
            }
            bounds(schema, items.len() as i64, "array", path, issues);
        }
        Value::String(s) => {
            if let Some(pattern) = schema["pattern"].as_str() {
                if schema["format"] == "uuid" {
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
                } else if s.len() != 64
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    let regex = format!("/{pattern}/u");
                    issues.push(json!({"origin":"string","code":"invalid_format","format":"regex","pattern":regex,"path":path,"message":format!("Invalid string: must match pattern {regex}")}));
                }
            }
            bounds(
                schema,
                s.encode_utf16().count() as i64,
                "string",
                path,
                issues,
            );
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
    const SAFE: i64 = 9_007_199_254_740_991;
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
