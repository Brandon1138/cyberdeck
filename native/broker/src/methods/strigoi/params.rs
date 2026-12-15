//! Private extension of the phase-1 Zod parser for Strigoi refinements.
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
        .filter(|e| e["name"].as_str().is_some_and(|s| METHODS.contains(&s)))
        .map(|e| {
            (
                e["name"].as_str().expect("B2 name").to_owned(),
                e["params"].clone(),
            )
        })
        .collect()
});

pub(super) fn parse(method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
    let Some(schema) = SCHEMAS.get(method).filter(|s| s["type"] == "object") else {
        return Ok(Value::Null);
    };
    let input = raw.decode()?;
    let mut issues = Vec::new();
    let result = validate(schema, Some(&input), &mut Vec::new(), &mut issues);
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

fn validate(
    schema: &Value,
    input: Option<&Value>,
    path: &mut Vec<Value>,
    issues: &mut Vec<Value>,
) -> Value {
    let value = input.unwrap_or(&Value::Null);
    if let Some(literal) = schema.get("const") {
        if literal != value {
            issues.push(json!({"code":"invalid_value","values":[literal],"path":path,"message":"Invalid input: expected 1"}));
        }
        return literal.clone();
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
            return out;
        }
        Value::Array(items) => {
            let mut checked = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                path.push(json!(i));
                checked.push(validate(&schema["items"], Some(item), path, issues));
                path.pop();
            }
            bounds(schema, items.len() as i64, "array", path, issues);
            if path.last().is_some_and(|k| k == "handledSourceIds")
                && items.iter().all(Value::is_string)
                && items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<HashSet<_>>()
                    .len()
                    != items.len()
            {
                issues.push(json!({"code":"custom","path":path,"message":"Duplicate handled IDs"}));
            }
            return Value::Array(checked);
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
                    let regex = format!("/{pattern}/");
                    issues.push(json!({"origin":"string","code":"invalid_format","format":"regex","pattern":regex,"path":path,"message":format!("Invalid string: must match pattern {regex}")}));
                }
            }
            if let Some(key @ ("prose" | "account")) = path.last().and_then(Value::as_str) {
                if jsjson::node_utf8(s).len() > 32768 {
                    let msg = if key == "prose" {
                        "Invalid input"
                    } else {
                        "Prose exceeds UTF-8 byte limit"
                    };
                    issues.push(json!({"code":"custom","path":path,"message":msg}));
                }
                if key == "account" && blank(s) {
                    issues.push(
                        json!({"code":"custom","path":path,"message":"Adoption account required"}),
                    );
                }
            }
            bounds(schema, jsjson::utf16_len(s) as i64, "string", path, issues);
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
