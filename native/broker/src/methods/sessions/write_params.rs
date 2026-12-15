//! Only the Zod subset in the ten Fleet and catalog RPCs. The inventory
//! supplies declared key order, required keys, defaults, bounds and patterns.
use super::{RequestParams, WRITE_METHODS, params::wrong_type};
use crate::{jsjson, methods::invalid, projection::sessions::valid_uuid, protocol::MethodResult};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

static SCHEMAS: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
    let inventory = jsjson::parse(include_str!(
        "../../../../../docs/architecture/rust-port/methods.json"
    ))
    .expect("B2 contract");
    inventory["methods"]
        .as_array()
        .expect("B2 methods")
        .iter()
        .filter_map(|row| {
            let name = row["name"].as_str()?;
            (WRITE_METHODS.contains(&name) || name == "fleet.reattach")
                .then(|| (name.to_owned(), row["params"].clone()))
        })
        .collect()
});

pub(super) fn parse(method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
    let input = raw.decode()?;
    let mut issues = Vec::new();
    let value = validate(&SCHEMAS[method], Some(&input), &mut vec![], &mut issues);
    if issues.is_empty() {
        Ok(value)
    } else {
        Err(invalid(&issues))
    }
}

pub(super) fn space(c: char) -> bool {
    c == '\u{feff}' || c.is_whitespace() && c != '\u{85}'
}

fn validate(
    schema: &Value,
    input: Option<&Value>,
    path: &mut Vec<String>,
    issues: &mut Vec<Value>,
) -> Value {
    let value = input.unwrap_or(&Value::Null);
    // Only nullable strings in this slice. Zod nullable forwards errors
    // directly to the inner schema for non-null and missing inputs.
    let rule = if schema["anyOf"].is_array() {
        if input.is_some_and(Value::is_null) {
            return Value::Null;
        }
        &schema["anyOf"][0]
    } else {
        schema
    };
    if let Some(options) = rule["enum"].as_array() {
        if path.last().is_some_and(|k| k == "view") && value == "workers" {
            return "live".into();
        }
        if !options.contains(value) {
            let choices = options
                .iter()
                .map(|v| jsjson::stringify(v).expect("enum literal"))
                .collect::<Vec<_>>()
                .join("|");
            issues.push(json!({"code":"invalid_value","values":options,"path":path,
                "message":format!("Invalid option: expected one of {choices}")}));
            return Value::Null;
        }
        return value.clone();
    }
    let ty = rule["type"].as_str().expect("write schema type");
    let expected = match ty {
        "object" if rule["additionalProperties"].is_object() => "record",
        "integer" => "number",
        other => other,
    };
    match expected {
        "object" if value.is_object() => {
            let mut out = json!({});
            for (key, field) in rule["properties"].as_object().expect("object fields") {
                if value.get(key).is_none() {
                    if let Some(default) = field.get("default") {
                        out[key] = default.clone();
                        continue;
                    }
                    if !rule["required"]
                        .as_array()
                        .is_some_and(|required| required.iter().any(|k| k == key))
                    {
                        continue;
                    }
                }
                path.push(key.clone());
                out[key] = validate(field, value.get(key), path, issues);
                path.pop();
            }
            out
        }
        "record" if value.is_object() => {
            let mut out = json!({});
            for (key, item) in value.as_object().expect("object") {
                if key == "__proto__" {
                    continue;
                }
                path.push(key.clone());
                out[key] = validate(&rule["additionalProperties"], Some(item), path, issues);
                path.pop();
            }
            out
        }
        "boolean" if value.is_boolean() => value.clone(),
        "number" if value.is_number() => {
            let n = value.as_f64().expect("number");
            if n.fract() != 0.0 {
                issues.push(
                    json!({"expected":"int","format":"safeint","code":"invalid_type","path":path,
                    "message":"Invalid input: expected int, received number"}),
                );
            } else {
                let safe = jsjson::MAX_SAFE_INTEGER as i64;
                if n.abs() > safe as f64 {
                    let big = n > 0.;
                    let key = if big { "maximum" } else { "minimum" };
                    issues.push(json!({"code":if big{"too_big"}else{"too_small"},(key):if big{safe}else{-safe},
                        "note":"Integers must be within the safe integer range.","origin":"int","inclusive":true,"path":path,
                        "message":if big{"Too big: expected int to be <=9007199254740991"}else{"Too small: expected int to be >=-9007199254740991"}}));
                }
                let inclusive = rule.get("minimum").is_some();
                if n < 0. || !inclusive && n == 0. {
                    let op = if inclusive { ">=" } else { ">" };
                    issues.push(json!({"origin":"number","code":"too_small","minimum":0,"inclusive":inclusive,
                        "path":path,"message":format!("Too small: expected number to be {op}0")}));
                }
            }
            value.clone()
        }
        "string" if value.is_string() => {
            let s = value.as_str().expect("string");
            let s = if rule["x-normalize"] == "trim" {
                s.trim_matches(space)
            } else {
                s
            };
            string_checks(rule, s, path, issues);
            s.into()
        }
        _ => {
            let mut error = wrong_type(None, expected, input);
            error["path"] = json!(path);
            issues.push(error);
            Value::Null
        }
    }
}

fn string_checks(rule: &Value, s: &str, path: &[String], issues: &mut Vec<Value>) {
    let pattern = || format!("/{}/", rule["pattern"].as_str().expect("pattern"));
    match rule["format"].as_str(){
        Some("uuid") if !valid_uuid(s)=>issues.push(json!({"origin":"string","code":"invalid_format",
            "format":"uuid","pattern":pattern(),"path":path,"message":"Invalid UUID"})),
        Some("starts_with") if !s.starts_with('/')=>issues.push(json!({"origin":"string","code":"invalid_format",
            "format":"starts_with","prefix":"/","path":path,"message":"Invalid string: must start with \"/\""})),
        Some("date-time") if !(s.len()>=20 && s.as_bytes()[10]==b'T' && s.as_bytes()[16]==b':'
            && s.as_bytes()[17]<b'6' && s.ends_with('Z') && OffsetDateTime::parse(s,&Rfc3339).is_ok())=>
            issues.push(json!({"origin":"string","code":"invalid_format","format":"datetime",
                "pattern":pattern(),"path":path,"message":"Invalid ISO datetime"})),
        _=>{}
    }
    if rule["x-refinement"] == true && !s.starts_with('/') {
        issues.push(
            json!({"code":"custom","path":path,"message":"projectRoot must be an absolute path"}),
        );
    }
    if rule["pattern"] == "^[a-z][a-z0-9-]*$"
        && !(s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && s.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'))
    {
        issues.push(
            json!({"origin":"string","code":"invalid_format","format":"regex","pattern":pattern(),
            "path":path,"message":"provider id must be a lowercase slug"}),
        );
    }
    let len = char::decode_utf16(jsjson::utf16_units(s)).count() as u64;
    if let Some(min) = rule["minLength"].as_u64()
        && len < min
    {
        issues.push(
            json!({"origin":"string","code":"too_small","minimum":min,"inclusive":true,"path":path,
            "message":format!("Too small: expected string to have >={min} characters")}),
        );
    }
    if let Some(max) = rule["maxLength"].as_u64()
        && len > max
    {
        issues.push(
            json!({"origin":"string","code":"too_big","maximum":max,"inclusive":true,"path":path,
            "message":format!("Too big: expected string to have <={max} characters")}),
        );
    }
}
