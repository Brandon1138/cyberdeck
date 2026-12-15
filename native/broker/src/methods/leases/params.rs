//! B2 input schemas and the Zod checks not expressible in those schemas.
//! Keep the validation subset aligned with methods/agents/params.rs.
use super::*;
use crate::projection::sessions::valid_uuid;
use std::sync::LazyLock;
use time::format_description::well_known::Rfc3339;

pub(super) fn receipt(name: &str, raw: &Value) -> MethodResult {
    static SCHEMAS: LazyLock<Value> = LazyLock::new(|| {
        jsjson::parse(include_str!("receipts.json")).expect("coordination receipt schemas")
    });
    let mut issues = vec![];
    let result = validate(&SCHEMAS[name], Some(raw), &mut vec![], &mut issues);
    if !issues.is_empty() {
        return Err(crate::methods::invalid(&issues));
    }
    Ok(result)
}

pub(super) fn schema(method: &str) -> &'static Value {
    static SCHEMAS: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
        let contract = jsjson::document(include_str!(
            "../../../../../docs/architecture/rust-port/methods.json"
        ))
        .expect("B2 contract");
        array(&contract["methods"])
            .iter()
            .filter(|m| matches!(text(&m["name"]), LEASE | SUBMIT | HANDOFF | EVENTS))
            .map(|m| (text(&m["name"]).to_owned(), m["params"].clone()))
            .collect()
    });
    &SCHEMAS[method]
}

pub(super) fn parse(method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
    if method == SUBMIT {
        return event::parse(raw);
    }
    let mut input = raw.decode()?;
    let schema = schema(method);
    for k in ["reason", "directive"] {
        if let Some(s) = input[k].as_str()
            && schema["properties"][k]["x-normalize"] == "trim"
        {
            input[k] = store::coordination_write::trim(s).into();
        }
    }
    let mut issues = Vec::new();
    let v = validate(schema, Some(&input), &mut Vec::new(), &mut issues);
    if method == LEASE
        && !issues
            .iter()
            .any(|i| matches!(text(&i["code"]), "invalid_type" | "invalid_value"))
    {
        let mut custom = |key: &str, message: &str| {
            issues.push(json!({"code":"custom","message":message,"path":[key]}))
        };
        if v["scope"] == "worker" && v.get("workerId").is_none() {
            custom("workerId", "scope worker requires workerId");
        }
        if v["scope"] == "wave" && v.get("waveId").is_none() {
            custom("waveId", "scope wave requires waveId");
        }
        if v["action"] == "transfer" && v.get("newControllerSessionId").is_none() {
            custom(
                "newControllerSessionId",
                "transfer requires newControllerSessionId",
            );
        }
        if v["preview"] == true && !matches!(text(&v["action"]), "adopt" | "acquire") {
            custom("preview", "preview is only defined for acquire and adopt");
        }
    }
    if !issues.is_empty() {
        return Err(crate::methods::invalid(&issues));
    }
    Ok(v)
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
    if let Some(scopes) = schema["oneOf"].as_array() {
        if let Some(scope) = scopes
            .iter()
            .find(|s| s["properties"]["kind"]["const"] == value["kind"])
        {
            return validate(scope, input, path, issues);
        }
        if value.is_object() {
            path.push(json!("kind"));
            issues.push(json!({"code":"invalid_union","errors":[],"note":"No matching discriminator",
                "discriminator":"kind","options":["fleet","worktree","session-family"],"path":path,
                "message":"Invalid discriminator value. Expected 'fleet' | 'worktree' | 'session-family'"}));
            path.pop();
            return Value::Null;
        }
        return validate(&scopes[0], input, path, issues);
    }
    if let Some(literal) = schema.get("const") {
        if input != Some(literal) {
            let quoted = jsjson::stringify(literal).expect("constant literal");
            issues.push(json!({"code":"invalid_value","values":[literal],"path":path,"message":format!("Invalid input: expected {quoted}")}));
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
        if matches!(ty, "array" | "string") {
            wrong_length(value, schema, path, issues);
        }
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
            return Value::Array(checked);
        }
        Value::String(s) => {
            let field = path.last().map(text);
            let s = if field == Some("directive") {
                store::coordination_write::trim(s)
            } else {
                s
            };
            if let Some(pattern) = schema["pattern"].as_str() {
                if schema["format"] == "uuid" && !valid_uuid(s) {
                    issues.push(json!({"origin":"string","code":"invalid_format","format":"uuid","pattern":format!("/{pattern}/"),"path":path,"message":"Invalid UUID"}));
                }
                if schema["format"] == "date-time"
                    && !(s.ends_with('Z')
                        && s.as_bytes().get(10) == Some(&b'T')
                        && s.as_bytes().get(17).is_some_and(|c| *c < b'6')
                        && OffsetDateTime::parse(s, &Rfc3339).is_ok())
                {
                    issues.push(json!({"origin":"string","code":"invalid_format","format":"datetime","pattern":format!("/{pattern}/"),"path":path,"message":"Invalid ISO datetime"}));
                }
            }
            bounds(schema, zod_len(s) as i64, "string", path, issues);
            if field == Some("controllerId") && valid_uuid(s) {
                issues.push(json!({"code":"custom","path":path,"message":"controllerId must identify a stable family/scope, not a conversation UUID"}));
            }
            if field == Some("worktreePath")
                && schema.get("maxLength").is_none()
                && !s.starts_with('/')
            {
                issues.push(
                    json!({"code":"custom","path":path,"message":"worktreePath must be absolute"}),
                );
            }
            return s.into();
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

// Zod runs min/max checks on any value with a length, even when its type
// already failed. The origin of the diagnostic follows the actual value.
fn wrong_length(value: &Value, schema: &Value, path: &[Value], issues: &mut Vec<Value>) {
    let (min, max) = if schema["type"] == "array" {
        ("minItems", "maxItems")
    } else {
        ("minLength", "maxLength")
    };
    let (origin, len, verb, suffix) = match value {
        Value::Array(a) => ("array", a.len() as f64, "have", " items"),
        Value::String(s) => ("string", zod_len(s) as f64, "have", " characters"),
        Value::Object(map) if map.contains_key("length") => {
            ("unknown", numeric_length(&map["length"]), "be", "")
        }
        _ => return,
    };
    if let Some(bound) = schema[min].as_u64()
        && (len.is_nan() || len < bound as f64)
    {
        issues.push(json!({"origin":origin,"code":"too_small","minimum":bound,"inclusive":true,
             "path":path,"message":format!("Too small: expected {origin} to {verb} >={bound}{suffix}")}));
    }
    if let Some(bound) = schema[max].as_u64()
        && (len.is_nan() || len > bound as f64)
    {
        issues.push(json!({"origin":origin,"code":"too_big","maximum":bound,"inclusive":true,
             "path":path,"message":format!("Too big: expected {origin} to {verb} <={bound}{suffix}")}));
    }
}

fn numeric_length(mut value: &Value) -> f64 {
    let mut nested = false;
    while let Value::Array(items) = value {
        match items.as_slice() {
            [] => return 0.,
            [single] => value = single,
            _ => return f64::NAN,
        }
        nested = true;
    }
    match value {
        Value::Null => 0.,
        Value::Bool(v) if !nested => u8::from(*v) as f64,
        Value::String(raw) => {
            let s = store::coordination_write::trim(raw);
            if s.is_empty() {
                return 0.;
            }
            for (prefix, radix) in [("0x", 16), ("0b", 2), ("0o", 8)] {
                if let Some(rest) = s
                    .strip_prefix(prefix)
                    .or_else(|| s.strip_prefix(&prefix.to_ascii_uppercase()))
                {
                    return u64::from_str_radix(rest, radix).map_or(f64::NAN, |v| v as f64);
                }
            }
            s.parse().unwrap_or(f64::NAN)
        }
        _ => value.as_f64().unwrap_or(f64::NAN),
    }
}
