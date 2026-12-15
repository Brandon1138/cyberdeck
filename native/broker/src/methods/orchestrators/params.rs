//! The five Zod objects share the same ordered B2 input schema subset.
use super::*;
use std::sync::LazyLock;
use time::format_description::well_known::Rfc3339;

static SCHEMAS: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
    let contract = jsjson::document(include_str!(
        "../../../../../docs/architecture/rust-port/methods.json"
    ))
    .expect("B2 contract");
    contract["methods"]
        .as_array()
        .expect("methods")
        .iter()
        .filter(|m| METHODS.contains(&text(&m["name"])))
        .map(|m| (text(&m["name"]).to_owned(), m["params"].clone()))
        .collect()
});

pub(super) fn parse(method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
    let schema = SCHEMAS
        .get(method)
        .ok_or_else(|| RpcError::new("METHOD_NOT_FOUND", format!("Unknown method {method}")))?;
    let input = raw.decode()?;
    let mut issues = vec![];
    let result = validate(schema, Some(&input), &mut vec![], &mut issues);
    if !issues.is_empty() {
        return Err(crate::methods::invalid(&issues));
    }
    Ok(result)
}

fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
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
                .map(|v| jsjson::stringify(v).expect("enum literal"))
                .collect::<Vec<_>>()
                .join("|");
            issues.push(json!({"code":"invalid_value","values":options,"path":path,"message":format!("Invalid option: expected one of {choices}")}));
            return Value::Null;
        }
        return value.clone();
    }
    let field = path.last().map(text).unwrap_or_default();
    let expected = if field == "projectRoot" {
        if value.is_null() {
            return Value::Null;
        }
        "string"
    } else {
        text(&schema["type"])
    };
    let received = match input {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    };
    if expected != received {
        issues.push(json!({"expected":expected,"code":"invalid_type","path":path,"message":format!("Invalid input: expected {expected}, received {received}")}));
        return Value::Null;
    }
    if value.is_object() {
        let mut out = json!({});
        for (key, rule) in schema["properties"].as_object().expect("object schema") {
            if key == "approval"
                && value[key]["quote"]
                    .as_str()
                    .is_some_and(|s| trim(s).is_empty())
            {
                continue;
            }
            if value.get(key).is_none()
                && !schema["required"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|k| k == key))
            {
                if let Some(default) = rule.get("default") {
                    out[key] = default.clone();
                }
                continue;
            }
            path.push(json!(key));
            out[key] = validate(rule, value.get(key), path, issues);
            path.pop();
        }
        return out;
    }
    let Some(s) = value.as_str() else {
        return value.clone();
    };
    let s = if schema["x-normalize"] == "trim" {
        trim(s)
    } else {
        s
    };
    // Installed Zod counts Unicode code points, including one per lone surrogate.
    let n = char::decode_utf16(jsjson::utf16_units(s)).count() as u64;
    if let Some(min) = schema["minLength"].as_u64().filter(|&min| n < min) {
        issues.push(
            json!({"origin":"string","code":"too_small","minimum":min,"inclusive":true,"path":path,
            "message":format!("Too small: expected string to have >={min} characters")}),
        );
    }
    if let Some(max) = schema["maxLength"].as_u64().filter(|&max| n > max) {
        issues.push(
            json!({"origin":"string","code":"too_big","maximum":max,"inclusive":true,"path":path,
            "message":format!("Too big: expected string to have <={max} characters")}),
        );
    }
    let invalid = match field {
        "sessionId" | "actorSessionId" if !crate::projection::sessions::valid_uuid(s) => {
            Some(("uuid", "Invalid UUID"))
        }
        "provider"
            if !s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                || !s
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-') =>
        {
            Some(("regex", "provider id must be a lowercase slug"))
        }
        "grantedAt" if !datetime(s) => Some(("datetime", "Invalid ISO datetime")),
        "projectRoot" if !s.starts_with('/') => {
            issues.push(json!({"code":"custom","path":path,"message":"projectRoot must be an absolute path"}));
            None
        }
        _ => None,
    };
    if let Some((format, message)) = invalid {
        issues.push(
            json!({"origin":"string","code":"invalid_format","format":format,
            "pattern":format!("/{}/",text(&schema["pattern"])),"path":path,"message":message}),
        );
    }
    s.into()
}

fn datetime(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 20
        && b[10] == b'T'
        && b[16] == b':'
        && b[17] < b'6'
        && (s.ends_with('Z') || matches!(b[b.len() - 6], b'+' | b'-'))
        && OffsetDateTime::parse(s, &Rfc3339).is_ok()
}
