//! Zod subset shared by control-plane input and persisted rows. Keep this
//! interpreter bounded by the schema, including on malformed nested input.
use super::super::{Result, StoreError, list, wire};
use crate::jsjson;
use serde_json::{Value, json};
use std::sync::LazyLock;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

static RECORDS: LazyLock<Value> = LazyLock::new(|| {
    jsjson::parse(include_str!("../projection/agents/records.json")).expect("R3b record schemas")
});
static METHODS: LazyLock<Value> = LazyLock::new(|| {
    let contract = jsjson::parse(include_str!(
        "../../../../docs/architecture/rust-port/methods.json"
    ))
    .expect("B2 contract");
    let mut schemas = json!({});
    for method in list(&contract, "methods") {
        if let Some(name) = method["name"].as_str().filter(|n| {
            n.starts_with("job.")
                || n.contains("workflow.")
                || matches!(
                    *n,
                    "agent.instruction.flush"
                        | "nvim.bind"
                        | "fleet.project.add"
                        | "fleet.project.remove"
                )
        }) {
            schemas[name] = method["params"].clone();
        }
    }
    schemas
});

pub(crate) fn params(name: &str, input: &Value) -> std::result::Result<Value, Vec<Value>> {
    check(&METHODS[name], input, false)
}
pub(in crate::store) fn schema(name: &str) -> &'static Value {
    &RECORDS[name]
}
pub(crate) fn parse(name: &str, input: &Value) -> Result<Value> {
    parse_as(&RECORDS[name], input, matches!(name, "run" | "message"))
}
pub(crate) fn parse_as(schema: &Value, input: &Value, workflow: bool) -> Result<Value> {
    check(schema, input, workflow).map_err(|issues| {
        StoreError::diagnostic(
            "INVALID_REQUEST",
            jsjson::pretty(&issues).unwrap_or_default(),
            None,
        )
    })
}
pub(super) fn report(input: &Value) -> Result<Value> {
    parse_as(&METHODS["job.report"]["properties"]["report"], input, false)
}
pub(super) fn cancellation(input: &Value) -> Result<Value> {
    // CancellationResultSchema uses the same JobId and ControlPlaneErrorCode
    // schemas as JobReport. Reuse the contract's complete error vocabulary.
    static RESULT: LazyLock<Value> = LazyLock::new(|| {
        let report = &METHODS["job.report"]["properties"]["report"]["properties"];
        let failure = list(&report["result"], "oneOf")
            .iter()
            .find(|branch| branch["properties"]["outcome"]["const"] == "failed")
            .expect("failed report branch");
        let code = &failure["properties"]["error"]["properties"]["code"];
        json!({"oneOf":[
            {"type":"object","properties":{"accepted":{"const":true},"jobId":report["jobId"]},"required":["accepted","jobId"]},
            {"type":"object","properties":{"accepted":{"const":false},"jobId":report["jobId"],"code":code},"required":["accepted","jobId","code"]}
        ]})
    });
    parse_as(&RESULT, input, false)
}
pub(super) fn check(
    schema: &Value,
    input: &Value,
    workflow: bool,
) -> std::result::Result<Value, Vec<Value>> {
    let mut issues = vec![];
    let result = validate(schema, Some(input), &mut vec![], &mut issues, workflow);
    if issues.is_empty() {
        Ok(result)
    } else {
        Err(issues)
    }
}
pub(super) fn pretty(mut issues: Vec<Value>) -> String {
    issues.sort_by_key(|i| list(i, "path").len());
    issues
        .into_iter()
        .map(|issue| {
            let mut line = format!("✖ {}", issue["message"].as_str().unwrap_or_default());
            for (i, key) in list(&issue, "path").iter().enumerate() {
                if i == 0 {
                    line.push_str("\n  → at ")
                }
                if let Some(k) = key.as_str() {
                    if i > 0 {
                        line.push('.')
                    }
                    line.push_str(k);
                } else {
                    line.push_str(&format!("[{}]", key.as_u64().unwrap_or_default()))
                }
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn kind(input: Option<&Value>) -> &'static str {
    match input {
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
    workflow: bool,
) -> Value {
    let v = input.unwrap_or(&Value::Null);
    let received = kind(input);
    if let Some(choices) = schema["oneOf"].as_array() {
        if !v.is_object() {
            issues.push(json!({"code":"invalid_type","expected":"object","path":path,"message":format!("Invalid input: expected object, received {received}")}));
            return Value::Null;
        }
        let key = choices[0]["required"][0]
            .as_str()
            .expect("discriminated union");
        if let Some(choice) = choices
            .iter()
            .find(|c| c["properties"][key]["const"] == v[key])
        {
            return validate(choice, input, path, issues, workflow);
        }
        let options: Vec<_> = choices
            .iter()
            .map(|c| &c["properties"][key]["const"])
            .collect();
        let expected = options
            .iter()
            .map(|s| match s.as_str() {
                Some(text) => format!("'{text}'"),
                None => format!("'{}'", jsjson::stringify(s).unwrap_or_default()),
            })
            .collect::<Vec<_>>()
            .join(" | ");
        path.push(key.into());
        issues.push(json!({"code":"invalid_union","errors":[],"note":"No matching discriminator","discriminator":key,"options":options,"path":path,"message":format!("Invalid discriminator value. Expected {expected}")}));
        path.pop();
        return Value::Null;
    }
    if let Some(literal) = schema.get("const") {
        if literal != v {
            let expected = jsjson::stringify(literal).unwrap_or_default();
            issues.push(json!({"code":"invalid_value","values":[literal],"path":path,"message":format!("Invalid input: expected {expected}")}));
        }
        return literal.clone();
    }
    if let Some(options) = schema["enum"].as_array()
        && !options.contains(v)
    {
        let expected = options
            .iter()
            .filter_map(|s| jsjson::stringify(s).ok())
            .collect::<Vec<_>>()
            .join("|");
        issues.push(json!({"code":"invalid_value","values":options,"path":path,"message":format!("Invalid option: expected one of {expected}")}));
        return Value::Null;
    }
    let ty = schema["type"].as_str().unwrap_or_default();
    let expected = if ty == "integer" { "number" } else { ty };
    if expected != received {
        issues.push(json!({"expected":expected,"code":"invalid_type","path":path,"message":format!("Invalid input: expected {expected}, received {received}")}));
        // Zod still runs length refinements after a type error, with the
        // origin and wording of the received value.
        if matches!(ty, "string" | "array") {
            match v {
                Value::String(s) => {
                    length_bounds(schema, jsjson::utf16_len(s) as f64, "string", path, issues)
                }
                Value::Array(a) => length_bounds(schema, a.len() as f64, "array", path, issues),
                Value::Object(o) if o.contains_key("length") => {
                    let len = length_number(&v["length"]);
                    length_bounds(schema, len, "unknown", path, issues);
                }
                _ => {}
            }
        }
        return Value::Null;
    }
    match v {
        Value::Object(_) => {
            let mut out = json!({});
            for (key, field) in schema["properties"].as_object().expect("object schema") {
                if v.get(key).is_none() {
                    if let Some(default) = field.get("default") {
                        out[key] = default.clone();
                        continue;
                    }
                    if !list(schema, "required").iter().any(|k| k == key) {
                        continue;
                    }
                }
                path.push(json!(key));
                out[key] = validate(field, v.get(key), path, issues, workflow);
                path.pop();
            }
            out
        }
        Value::Array(a) => {
            let mut out = Vec::with_capacity(a.len());
            for (i, item) in a.iter().enumerate() {
                path.push(i.into());
                out.push(validate(
                    &schema["items"],
                    Some(item),
                    path,
                    issues,
                    workflow,
                ));
                path.pop();
            }
            length_bounds(schema, a.len() as f64, "array", path, issues);
            Value::Array(out)
        }
        Value::String(s) => {
            let key = path.last().and_then(Value::as_str).unwrap_or_default();
            let raw =
                if schema["x-normalize"] == "trim" || workflow && matches!(key, "name" | "text") {
                    wire::trim(s)
                } else {
                    s.as_str()
                };
            let format = schema["format"].as_str().unwrap_or_default();
            if format == "uuid" && !uuid(raw) {
                issues.push(json!({"origin":"string","code":"invalid_format","format":"uuid","pattern":jsjson::UUID_PATTERN,"path":path,"message":"Invalid UUID"}))
            }
            if format == "date-time" && !datetime(raw) {
                let pattern = &METHODS["job.report"]["properties"]["report"]["properties"]["reportedAt"]
                    ["pattern"];
                issues.push(json!({"origin":"string","code":"invalid_format","format":"datetime","pattern":format!("/{}/",pattern.as_str().unwrap_or_default()),"path":path,"message":"Invalid ISO datetime"}))
            }
            if format == "starts_with" && !raw.starts_with('/') {
                issues.push(json!({"origin":"string","code":"invalid_format","format":"starts_with","prefix":"/","path":path,"message":"Invalid string: must start with \"/\""}))
            } else if matches!(key, "path" | "cwd") && !raw.starts_with('/') {
                issues.push(json!({"code":"custom","path":path,"message":format!("{key} must be an absolute path")}))
            }
            if key == "provider"
                && (!raw.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                    || !raw
                        .bytes()
                        .all(|c| c == b'-' || c.is_ascii_lowercase() || c.is_ascii_digit()))
            {
                issues.push(json!({"origin":"string","code":"invalid_format","format":"regex","pattern":"/^[a-z][a-z0-9-]*$/","path":path,"message":"provider id must be a lowercase slug"}))
            }
            if key == "executor" && raw != "host" {
                issues
                    .push(json!({"code":"custom","path":path,"message":"JOB_EXECUTOR_UNSUPPORTED"}))
            }
            length_bounds(
                schema,
                jsjson::utf16_len(raw) as f64,
                "string",
                path,
                issues,
            );
            raw.into()
        }
        Value::Number(n) => {
            let n = n.as_f64().unwrap_or_default();
            if ty == "integer" && n.fract() != 0.0 {
                issues.push(json!({"expected":"int","format":"safeint","code":"invalid_type","path":path,"message":"Invalid input: expected int, received number"}));
            } else if ty == "integer" {
                number_bounds(schema, n as i64, path, issues);
            } else if n < 0.0 {
                number_bounds(schema, -1, path, issues)
            }
            jsjson::number(n)
        }
        _ => v.clone(),
    }
}
pub(crate) fn uuid(s: &str) -> bool {
    wire::uuid(s)
        && (!s.eq_ignore_ascii_case("ffffffff-ffff-ffff-ffff-ffffffffffff")
            || s == "ffffffff-ffff-ffff-ffff-ffffffffffff")
}
pub(crate) fn datetime(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 20
        && b[10] == b'T'
        && b[16] == b':'
        && b[17] < b'6'
        && s.ends_with('Z')
        && OffsetDateTime::parse(s, &Rfc3339).is_ok()
}
fn number_bounds(schema: &Value, n: i64, path: &[Value], issues: &mut Vec<Value>) {
    const SAFE: i64 = jsjson::MAX_SAFE_INTEGER as i64;
    if !(-SAFE..=SAFE).contains(&n) {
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
    let greater = schema["exclusiveMinimum"].as_i64();
    let inclusive = greater.is_none();
    if let Some(bound) = greater.or_else(|| schema["minimum"].as_i64())
        && (n < bound || (!inclusive && n == bound))
    {
        let op = if inclusive { ">=" } else { ">" };
        issues.push(json!({"origin":"number","code":"too_small","minimum":bound,"inclusive":inclusive,"path":path,"message":format!("Too small: expected number to be {op}{bound}")}));
    }
    if let Some(bound) = schema["maximum"].as_i64()
        && bound != SAFE
        && n > bound
    {
        issues.push(json!({"origin":"number","code":"too_big","maximum":bound,"inclusive":true,"path":path,"message":format!("Too big: expected number to be <={bound}")}));
    }
}

// JS relational comparison of a JSON object's length property.
fn length_number(mut value: &Value) -> f64 {
    while let Value::Array(items) = value {
        if items.len() != 1 {
            return f64::NAN;
        }
        value = &items[0];
        if value.is_boolean() {
            return f64::NAN;
        }
    }
    match value {
        Value::Bool(true) => 1.0,
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let text = wire::trim(s);
            for (prefix, radix) in [("0x", 16), ("0b", 2), ("0o", 8)] {
                if text
                    .get(..2)
                    .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
                {
                    return u64::from_str_radix(&text[2..], radix).map_or(f64::NAN, |n| n as f64);
                }
            }
            text.parse().unwrap_or(f64::NAN)
        }
        _ => f64::NAN,
    }
}
fn length_bounds(schema: &Value, n: f64, origin: &str, path: &[Value], issues: &mut Vec<Value>) {
    let (min, max) = if schema["type"] == "string" {
        ("minLength", "maxLength")
    } else {
        ("minItems", "maxItems")
    };
    let (verb, suffix) = match origin {
        "string" => ("have", " characters"),
        "array" => ("have", " items"),
        _ => ("be", ""),
    };
    if let Some(bound) = schema[min].as_i64()
        && (n.is_nan() || n < bound as f64)
    {
        issues.push(json!({"origin":origin,"code":"too_small","minimum":bound,"inclusive":true,"path":path,"message":format!("Too small: expected {origin} to {verb} >={bound}{suffix}")}));
    }
    if let Some(bound) = schema[max].as_i64()
        && (n.is_nan() || n > bound as f64)
    {
        issues.push(json!({"origin":origin,"code":"too_big","maximum":bound,"inclusive":true,"path":path,"message":format!("Too big: expected {origin} to {verb} <={bound}{suffix}")}));
    }
}
