//! The inventory preserves the TS declaration order, defaults, trims and
//! strict objects. Refinements do not survive JSON Schema export.
use super::{RequestParams, RpcError};
use crate::{jsjson, methods::invalid, projection::sessions::valid_uuid};
use serde_json::{Value, json};
use std::sync::LazyLock;

static SCHEMAS: LazyLock<[Value; 2]> = LazyLock::new(|| {
    let contract = jsjson::document(include_str!(
        "../../../../../docs/architecture/rust-port/methods.json"
    ))
    .expect("method inventory");
    ["session.start", "session.startWithPrompt"].map(|name| {
        contract["methods"]
            .as_array()
            .expect("methods")
            .iter()
            .find(|m| m["name"] == name)
            .expect("session method")["params"]
            .clone()
    })
});

pub(super) fn parse(
    input: &(impl RequestParams + ?Sized),
    prompt: bool,
) -> Result<Value, RpcError> {
    let input = input.decode()?;
    let mut issues = Vec::new();
    let result = read(
        &SCHEMAS[usize::from(prompt)],
        Some(&input),
        &mut vec![],
        &mut issues,
    );
    if issues.is_empty() {
        Ok(result)
    } else {
        Err(invalid(&issues))
    }
}

fn read(
    schema: &Value,
    input: Option<&Value>,
    path: &mut Vec<Value>,
    issues: &mut Vec<Value>,
) -> Value {
    let raw = input.unwrap_or(&Value::Null);
    let received = match input {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::String(_)) => "string",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    };
    if let Some(choices) = schema["oneOf"].as_array() {
        if !raw.is_object() {
            issues.push(json!({"code":"invalid_type","expected":"object","path":path,"message":format!("Invalid input: expected object, received {received}")}));
        } else if let Some(action) = choices
            .iter()
            .find(|c| c["properties"]["action"]["const"] == raw["action"])
        {
            return read(action, input, path, issues);
        } else {
            path.push("action".into());
            issues.push(json!({"code":"invalid_union","errors":[],"note":"No matching discriminator","discriminator":"action","options":["write","delete"],"path":path,"message":"Invalid discriminator value. Expected 'write' | 'delete'"}));
            path.pop();
        }
        return Value::Null;
    }
    if let Some(options) = schema["enum"].as_array()
        && !options.contains(raw)
    {
        let expected = options
            .iter()
            .filter_map(|s| jsjson::stringify(s).ok())
            .collect::<Vec<_>>()
            .join("|");
        issues.push(json!({"code":"invalid_value","values":options,"path":path,"message":format!("Invalid option: expected one of {expected}")}));
        return Value::Null;
    }
    let kind = if schema["anyOf"].is_array() {
        if raw.is_null() {
            return Value::Null;
        }
        "string"
    } else {
        schema["type"].as_str().unwrap_or_default()
    };
    let expected = if kind == "integer" { "number" } else { kind };
    if expected != received {
        issues.push(json!({"expected":expected,"code":"invalid_type","path":path,"message":format!("Invalid input: expected {expected}, received {received}")}));
        return Value::Null;
    }
    match raw {
        Value::Object(object) => {
            let start = issues.len();
            let props = schema["properties"].as_object().expect("object schema");
            let mut out = json!({});
            for (key, field) in props {
                if !object.contains_key(key) {
                    if let Some(default) = field.get("default") {
                        out[key] = default.clone();
                        continue;
                    }
                    if !schema["required"]
                        .as_array()
                        .is_some_and(|required| required.iter().any(|k| k == key))
                    {
                        continue;
                    }
                }
                path.push(key.clone().into());
                out[key] = read(field, object.get(key), path, issues);
                path.pop();
            }
            if schema["additionalProperties"] == false {
                let keys: Vec<_> = object.keys().filter(|k| !props.contains_key(*k)).collect();
                if !keys.is_empty() {
                    let word = if keys.len() == 1 { "key" } else { "keys" };
                    let quoted = keys
                        .iter()
                        .map(|k| format!("\"{k}\""))
                        .collect::<Vec<_>>()
                        .join(", ");
                    issues.push(json!({"code":"unrecognized_keys","keys":keys,"path":path,"message":format!("Unrecognized {word}: {quoted}")}));
                }
            }
            if path.last().is_some_and(|k| k == "workspace")
                && out.get("worktreePath").is_none()
                && out["provisioning"] != "cyberdeck-provisioned"
                && issues[start..].iter().all(|i| {
                    matches!(
                        i["code"].as_str(),
                        Some("custom" | "too_small" | "too_big" | "invalid_format")
                    )
                })
                && let Some(mode) = out["provisioning"].as_str()
            {
                issues.push(json!({"code":"custom","path":["workspace","worktreePath"],"message":format!("worktreePath is required for provisioning {mode}")}));
            }
            out
        }
        Value::Array(values) => {
            let mut result = Vec::with_capacity(values.len().min(1024));
            for (i, item) in values.iter().enumerate() {
                path.push(i.into());
                result.push(read(&schema["items"], Some(item), path, issues));
                path.pop();
            }
            bounds(schema, values.len(), "array", path, issues);
            Value::Array(result)
        }
        Value::String(s) => {
            let value = if schema["x-normalize"] == "trim" {
                s.trim_matches(super::write_params::space)
            } else {
                s.as_str()
            };
            bounds(schema, jsjson::utf16_len(value), "string", path, issues);
            refine(value, path, issues);
            value.into()
        }
        Value::Number(_) if kind == "integer" => {
            match crate::store::jobs::schema::parse_as(schema, raw, false) {
                Ok(number) => number,
                Err(e) => {
                    if let Ok(Value::Array(rows)) = jsjson::parse(&e.to_string()) {
                        for mut row in rows {
                            row["path"] = json!(path);
                            issues.push(row)
                        }
                    } else {
                        issues.push(json!({"code":"custom","path":path,"message":e.to_string()}))
                    }
                    Value::Null
                }
            }
        }
        _ => raw.clone(),
    }
}

fn bounds(schema: &Value, n: usize, origin: &str, path: &[Value], issues: &mut Vec<Value>) {
    let (min, max, suffix) = if origin == "string" {
        ("minLength", "maxLength", "characters")
    } else {
        ("minItems", "maxItems", "items")
    };
    if let Some(bound) = schema[min].as_u64()
        && (n as u64) < bound
    {
        issues.push(json!({"origin":origin,"code":"too_small","minimum":bound,"inclusive":true,"path":path,"message":format!("Too small: expected {origin} to have >={bound} {suffix}")}))
    }
    if let Some(bound) = schema[max].as_u64()
        && n as u64 > bound
    {
        issues.push(json!({"origin":origin,"code":"too_big","maximum":bound,"inclusive":true,"path":path,"message":format!("Too big: expected {origin} to have <={bound} {suffix}")}))
    }
}
fn refine(value: &str, path: &[Value], issues: &mut Vec<Value>) {
    let key = path
        .iter()
        .rev()
        .find_map(Value::as_str)
        .unwrap_or_default();
    let mut custom =
        |message: &str| issues.push(json!({"code":"custom","path":path,"message":message}));
    match key{
        "provider" if !value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            ||!value.bytes().all(|b|b.is_ascii_lowercase()||b.is_ascii_digit()||b==b'-')=>{
            issues.push(json!({"origin":"string","code":"invalid_format","format":"regex","pattern":"/^[a-z][a-z0-9-]*$/","path":path,"message":"provider id must be a lowercase slug"}));
        }
        "parentSessionId" if !valid_uuid(value)=>issues.push(json!({"origin":"string","code":"invalid_format","format":"uuid","pattern":jsjson::UUID_PATTERN,"path":path,"message":"Invalid UUID"})),
        "cwd"|"projectRoot" if !value.starts_with('/')=>custom(&format!("{key} must be an absolute path")),
        "imageAttachments" if !value.starts_with('/')=>custom("image attachment must be an absolute path"),
        "worktreePath"|"repositoryPath"|"writableRoots" if !value.starts_with('/')=>custom("path must be absolute"),
        "branch"|"baseRef"=>{
            if value.starts_with('-'){custom("ref must not start with '-'")}
            if value.chars().any(|c|super::write_params::space(c)||"~^:?*[\\".contains(c)){custom("ref must not contain whitespace or git glob characters")}
            if value.contains(".."){custom("ref must not contain '..'")}
        }
        "path" if value.contains(['\\','\0'])||value.split('/').any(|part|matches!(part,""|"."|"..")||part.eq_ignore_ascii_case(".git"))=>custom("input must be a relative workspace file"),
        "sha256" if value.len()!=64||!value.bytes().all(|c|c.is_ascii_digit()||(b'a'..=b'f').contains(&c))=>issues.push(json!({"origin":"string","code":"invalid_format","format":"regex","pattern":"/^[a-f0-9]{64}$/","path":path,"message":"Invalid string: must match pattern /^[a-f0-9]{64}$/"})),
        _=>()
    }
}
