//! ClientFrameSchema's four branches. ZodError.message (including property and
//! issue order) goes directly on the wire, so serde's own diagnostics won't do.
use super::{ClientFrame, RequestFrame, RpcError};
use serde_json::{Value, json};
use uuid::{Uuid, Variant};

const MAX_SAFE: i64 = 9_007_199_254_740_991;
const UUID_PATTERN: &str = "/^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$/";

pub(super) fn client_frame(mut input: Value) -> Result<ClientFrame, RpcError> {
    let mut issues = Vec::new();
    if !input.is_object() {
        return Err(invalid(&[json!({
            "code":"invalid_type", "expected":"object", "path":[],
            "message":type_message("object", Some(&input))
        })]));
    }

    let frame = match input["type"].as_str() {
        Some("request") => {
            let id = integer(&input, "id", &mut issues);
            let method = string(&mut input, "method", &mut issues);
            let params = match input.get_mut("params") {
                Some(params) => params.take(),
                None => {
                    issues.push(json!({
                        "code":"invalid_type", "expected":"nonoptional", "path":["params"],
                        "message":type_message("nonoptional", None)
                    }));
                    Value::Null
                }
            };
            ClientFrame::Request(RequestFrame { id, method, params })
        }
        Some("input") => ClientFrame::Input {
            session_id: string(&mut input, "sessionId", &mut issues),
            data: string(&mut input, "data", &mut issues),
        },
        Some("resize") => ClientFrame::Resize {
            session_id: string(&mut input, "sessionId", &mut issues),
            cols: integer(&input, "cols", &mut issues),
            rows: integer(&input, "rows", &mut issues),
        },
        Some("detach") => ClientFrame::Detach {
            session_id: string(&mut input, "sessionId", &mut issues),
        },
        _ => {
            return Err(invalid(&[json!({
                "code":"invalid_union", "errors":[], "note":"No matching discriminator",
                "discriminator":"type", "options":["request","input","resize","detach"],
                "path":["type"],
                "message":"Invalid discriminator value. Expected 'request' | 'input' | 'resize' | 'detach'"
            })]));
        }
    };
    if issues.is_empty() {
        Ok(frame)
    } else {
        Err(invalid(&issues))
    }
}

fn invalid(issues: &[Value]) -> RpcError {
    RpcError::invalid_frame(
        serde_json::to_string_pretty(issues).unwrap_or_else(|_| "Invalid JSONL frame".to_owned()),
    )
}

fn type_message(expected: &str, value: Option<&Value>) -> String {
    let received = match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    };
    format!("Invalid input: expected {expected}, received {received}")
}

fn wrong_type(input: &Value, key: &str, expected: &str) -> Value {
    json!({
        "expected":expected, "code":"invalid_type", "path":[key],
        "message":type_message(expected, input.get(key))
    })
}

fn string(input: &mut Value, key: &str, issues: &mut Vec<Value>) -> String {
    if !input[key].is_string() {
        issues.push(wrong_type(input, key, "string"));
        if key == "method" && input[key].as_array().is_some_and(Vec::is_empty) {
            issues.push(json!({
                "origin":"array", "code":"too_small", "minimum":1, "inclusive":true,
                "path":[key], "message":"Too small: expected array to have >=1 items"
            }));
        }
        return String::new();
    }
    let Value::String(value) = input[key].take() else {
        unreachable!()
    };
    if key == "method" && value.is_empty() {
        issues.push(json!({
            "origin":"string", "code":"too_small", "minimum":1, "inclusive":true,
            "path":[key], "message":"Too small: expected string to have >=1 characters"
        }));
    }
    if key == "sessionId" && !valid_uuid(&value) {
        issues.push(json!({
            "origin":"string", "code":"invalid_format", "format":"uuid", "pattern":UUID_PATTERN,
            "path":[key], "message":"Invalid UUID"
        }));
    }
    value
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && Uuid::parse_str(value).is_ok_and(|id| {
            id.is_nil()
                || value == "ffffffff-ffff-ffff-ffff-ffffffffffff"
                || (id.get_variant() == Variant::RFC4122 && (1..=8).contains(&id.get_version_num()))
        })
}

fn integer(input: &Value, key: &str, issues: &mut Vec<Value>) -> u64 {
    let Some(value) = input[key].as_f64() else {
        issues.push(wrong_type(input, key, "number"));
        return 0;
    };
    if value.fract() != 0.0 {
        issues.push(json!({
            "expected":"int", "format":"safeint", "code":"invalid_type",
            "path":[key], "message":"Invalid input: expected int, received number"
        }));
        return 0;
    }
    if value.abs() > MAX_SAFE as f64 {
        let positive = value.is_sign_positive();
        let limit = if positive { "maximum" } else { "minimum" };
        issues.push(json!({
            "code":if positive { "too_big" } else { "too_small" },
            (limit):if positive { MAX_SAFE } else { -MAX_SAFE },
            "note":"Integers must be within the safe integer range.",
            "origin":"int", "inclusive":true, "path":[key],
            "message":if positive {
                "Too big: expected int to be <=9007199254740991"
            } else {
                "Too small: expected int to be >=-9007199254740991"
            }
        }));
    }
    let inclusive = key == "id";
    if value < 0.0 || (!inclusive && value == 0.0) {
        issues.push(json!({
            "origin":"number", "code":"too_small", "minimum":0, "inclusive":inclusive,
            "path":[key], "message":if inclusive {
                "Too small: expected number to be >=0"
            } else {
                "Too small: expected number to be >0"
            }
        }));
    }
    value as u64
}
