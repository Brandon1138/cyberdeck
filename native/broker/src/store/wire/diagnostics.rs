//! Build issues on the rejection path only. Lease and coordination embed
//! z.prettifyError. Plain instruction and binding folds expose ZodError.message.
use super::{SCHEMAS, list, normalize, timestamp, trim, uuid};
use crate::jsjson;
use serde_json::{Value, json};

const DATETIME: &str = r"/^(?:(?:\d\d[2468][048]|\d\d[13579][26]|\d\d0[48]|[02468][048]00|[13579][26]00)-02-29|\d{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12]\d|3[01])|(?:0[469]|11)-(?:0[1-9]|[12]\d|30)|(?:02)-(?:0[1-9]|1\d|2[0-8])))T(?:(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d+)?(?:Z))$/";

fn kind(input: Option<&Value>) -> &'static str {
    match input {
        None => "undefined",
        Some(Value::String(_)) => "string",
        Some(Value::Number(_)) => "number",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Null) => "null",
        Some(Value::Object(_)) => "object",
        Some(Value::Array(_)) => "array",
    }
}

fn display_path(parts: &[Value]) -> String {
    let mut result = String::new();
    for part in parts {
        if let Some(key) = part.as_str() {
            if !result.is_empty() {
                result.push('.');
            }
            result.push_str(key);
        } else {
            result.push_str(&format!("[{part}]"));
        }
    }
    result
}

pub(in crate::store) fn diagnostics(schema: &str, value: &Value, pretty: bool) -> String {
    let mut issues = Vec::new();
    inspect(&SCHEMAS[schema], Some(value), &mut Vec::new(), &mut issues);
    if !pretty {
        return jsjson::pretty(&issues).unwrap_or_default();
    }
    issues.sort_by_key(|issue| list(issue, "path").len());
    issues
        .into_iter()
        .map(|issue| {
            let path = display_path(list(&issue, "path"));
            let mut line = format!("✖ {}", issue["message"].as_str().unwrap_or_default());
            if !path.is_empty() {
                line.push_str(&format!("\n  → at {path}"));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn issue(issues: &mut Vec<Value>, path: &[Value], mut detail: Value, message: impl Into<String>) {
    detail["path"] = Value::Array(path.to_vec());
    detail["message"] = message.into().into();
    issues.push(detail);
}

// Only recurse along the compiled schema. Unknown receipt data is opaque.
fn inspect(schema: &Value, input: Option<&Value>, path: &mut Vec<Value>, issues: &mut Vec<Value>) {
    if schema.as_object().is_some_and(|s| s.is_empty()) {
        return;
    }
    let kind_found = kind(input);
    let value = input.unwrap_or(&Value::Null);
    let before = issues.len();
    let key = path
        .last()
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Some(expected) = schema.get("const") {
        if input != Some(expected) {
            let quoted = jsjson::stringify(expected).unwrap_or_default();
            issue(
                issues,
                path,
                json!({"code":"invalid_value","values":[expected]}),
                format!("Invalid input: expected {quoted}"),
            );
        }
        return;
    }
    if let Some(options) = schema["enum"].as_array() {
        if !options.contains(value) || input.is_none() {
            let names = options
                .iter()
                .filter_map(|v| jsjson::stringify(v).ok())
                .collect::<Vec<_>>()
                .join("|");
            issue(
                issues,
                path,
                json!({"code":"invalid_value","values":options}),
                format!("Invalid option: expected one of {names}"),
            );
        }
        return;
    }
    let ty = &schema["type"];
    let Some(ty) = ty.as_str().or_else(|| ty[0].as_str()) else {
        if normalize(schema, value, &key).map(jsjson::discard).is_err() {
            issue(
                issues,
                path,
                json!({"code":"invalid_union","errors":[]}),
                "Invalid input",
            );
        }
        return;
    };
    if kind_found == "null" && list(schema, "type").iter().any(|t| t == "null") {
        return;
    }
    let expected = if ty == "integer" { "number" } else { ty };
    if kind_found != expected {
        issue(
            issues,
            path,
            json!({"expected":expected,"code":"invalid_type"}),
            format!("Invalid input: expected {expected}, received {kind_found}"),
        );
        return;
    }
    if let Some(fields) = schema["properties"].as_object() {
        for (name, rule) in fields {
            if value.get(name).is_some() || list(schema, "required").iter().any(|k| k == name) {
                path.push(name.as_str().into());
                inspect(rule, value.get(name), path, issues);
                path.pop();
            }
        }
        if schema["additionalProperties"] == false
            && let Some(map) = value.as_object()
        {
            let extra: Vec<_> = map.keys().filter(|k| !fields.contains_key(*k)).collect();
            if !extra.is_empty() {
                let names = extra
                    .iter()
                    .map(|k| format!("\"{k}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                let plural = if extra.len() == 1 { "" } else { "s" };
                issue(
                    issues,
                    path,
                    json!({"code":"unrecognized_keys","keys":extra}),
                    format!("Unrecognized key{plural}: {names}"),
                );
            }
        }
    }
    if let Some(items) = value.as_array() {
        for (index, item) in items.iter().enumerate() {
            path.push(index.into());
            inspect(&schema["items"], Some(item), path, issues);
            path.pop();
        }
    }
    let size = match value {
        Value::Array(a) => a.len() as f64,
        Value::String(s) => {
            jsjson::utf16_len(if schema["x-trim"] == true { trim(s) } else { s }) as f64
        }
        Value::Number(n) => n.as_f64().unwrap_or_default(),
        _ => f64::NAN,
    };
    if ty == "integer" && size.fract() != 0.0 {
        issue(
            issues,
            path,
            json!({"expected":"int","format":"safeint","code":"invalid_type"}),
            "Invalid input: expected int, received number",
        );
        return;
    }
    if ty == "integer" && size.abs() > jsjson::MAX_SAFE_INTEGER as f64 {
        let (code, bound, sign, adj, limit) = if size > 0.0 {
            (
                "too_big",
                "maximum",
                "<=",
                "big",
                jsjson::MAX_SAFE_INTEGER as i64,
            )
        } else {
            (
                "too_small",
                "minimum",
                ">=",
                "small",
                -(jsjson::MAX_SAFE_INTEGER as i64),
            )
        };
        issue(
            issues,
            path,
            json!({"code":code,(bound):limit,"note":"Integers must be within the safe integer range.",
              "origin":"int","inclusive":true}),
            format!("Too {adj}: expected int to be {sign}{limit}"),
        );
        return;
    }
    for (field, lower, inclusive) in [
        ("minimum", true, true),
        ("exclusiveMinimum", true, false),
        ("minLength", true, true),
        ("minItems", true, true),
        ("maximum", false, true),
        ("exclusiveMaximum", false, false),
        ("maxLength", false, true),
        ("maxItems", false, true),
    ] {
        let Some(bound) = schema[field].as_f64() else {
            continue;
        };
        if if lower { size < bound } else { size > bound } || !inclusive && size == bound {
            let (code, limit, adj, cmp) = if lower {
                ("too_small", "minimum", "small", ">")
            } else {
                ("too_big", "maximum", "big", "<")
            };
            let relation = if inclusive {
                format!("{cmp}=")
            } else {
                cmp.into()
            };
            let (verb, suffix) = match expected {
                "string" => ("have", " characters"),
                "array" => ("have", " items"),
                _ => ("be", ""),
            };
            issue(
                issues,
                path,
                json!({"origin":expected,"code":code,(limit):schema[field],"inclusive":inclusive}),
                format!("Too {adj}: expected {expected} to {verb} {relation}{bound}{suffix}"),
            );
        }
    }
    if let Some(s) = value.as_str() {
        let format = match schema["format"].as_str() {
            Some("uuid") if !uuid(s) => Some(("uuid", jsjson::UUID_PATTERN, "Invalid UUID")),
            Some("date-time") if !timestamp(s, key == "grantedAt") => {
                Some(("datetime", DATETIME, "Invalid ISO datetime"))
            }
            _ => None,
        };
        if let Some((format, pattern, message)) = format {
            issue(
                issues,
                path,
                json!({"origin":"string","code":"invalid_format","format":format,"pattern":pattern}),
                message,
            );
        }
    }
    if issues.len() == before && normalize(schema, value, &key).map(jsjson::discard).is_err() {
        issue(issues, path, json!({"code":"custom"}), "Invalid input");
    }
}
