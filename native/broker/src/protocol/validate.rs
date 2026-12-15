//! ClientFrameSchema's four branches. ZodError.message (including property and
//! issue order) goes directly on the wire, so serde's own diagnostics won't do.
use super::{ClientFrame, RequestFrame, RpcError, syntax};
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::{Value, json, value::RawValue};
use std::fmt;
use uuid::{Uuid, Variant};

const MAX_SAFE: i64 = 9_007_199_254_740_991;
const UUID_PATTERN: &str = "/^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$/";

// RawValue's iterative scanner validates syntax without recursion, numeric
// conversion, or UTF-16 decoding. Borrow until we know which fields are used.
// Like JSON.parse, keep only the last occurrence of a duplicate field.
#[derive(Default)]
struct Envelope<'a> {
    kind: Option<&'a RawValue>,
    id: Option<&'a RawValue>,
    method: Option<&'a RawValue>,
    params: Option<&'a RawValue>,
    session: Option<&'a RawValue>,
    data: Option<&'a RawValue>,
    cols: Option<&'a RawValue>,
    rows: Option<&'a RawValue>,
}

impl<'de> Deserialize<'de> for Envelope<'de> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = Envelope<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a client frame")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = Envelope::default();
                while let Some(key) = map.next_key::<String>()? {
                    let value = Some(map.next_value::<&RawValue>()?);
                    match key.as_str() {
                        "type" => fields.kind = value,
                        "id" => fields.id = value,
                        "method" => fields.method = value,
                        "params" => fields.params = value,
                        "sessionId" => fields.session = value,
                        "data" => fields.data = value,
                        "cols" => fields.cols = value,
                        "rows" => fields.rows = value,
                        _ => {}
                    }
                }
                Ok(fields)
            }
        }
        de.deserialize_map(Fields)
    }
}

pub(super) fn client_frame(line: &str) -> Result<ClientFrame, RpcError> {
    let diagnostic = |error| syntax::message(line, &error);
    if !line.trim_start().starts_with('{') {
        let input: &RawValue = serde_json::from_str(line).map_err(diagnostic)?;
        return Err(invalid(&[json!({
            "code":"invalid_type", "expected":"object", "path":[],
            "message":type_message("object", Some(input))
        })]));
    }
    let input: Envelope = serde_json::from_str(line).map_err(diagnostic)?;
    let mut issues = Vec::new();
    let frame = match text(input.kind).as_deref() {
        Some("request") => {
            let id = integer(input.id, "id", &mut issues);
            let method = string(input.method, "method", &mut issues);
            let Some(params) = input.params else {
                issues.push(json!({
                    "code":"invalid_type", "expected":"nonoptional", "path":["params"],
                    "message":type_message("nonoptional", None)
                }));
                return Err(invalid(&issues));
            };
            if !issues.is_empty() {
                return Err(invalid(&issues));
            }
            ClientFrame::Request(RequestFrame {
                id,
                method,
                params: params.to_owned(),
            })
        }
        Some("input") => ClientFrame::Input {
            session_id: string(input.session, "sessionId", &mut issues),
            data: string(input.data, "data", &mut issues),
        },
        Some("resize") => ClientFrame::Resize {
            session_id: string(input.session, "sessionId", &mut issues),
            cols: integer(input.cols, "cols", &mut issues),
            rows: integer(input.rows, "rows", &mut issues),
        },
        Some("detach") => ClientFrame::Detach {
            session_id: string(input.session, "sessionId", &mut issues),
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

fn type_message(expected: &str, value: Option<&RawValue>) -> String {
    let received = match value.map(|v| v.get().as_bytes()[0]) {
        None => "undefined",
        Some(b'n') => "null",
        Some(b'f' | b't') => "boolean",
        Some(b'"') => "string",
        Some(b'[') => "array",
        Some(b'{') => "object",
        _ => "number",
    };
    format!("Invalid input: expected {expected}, received {received}")
}

fn wrong_type(input: Option<&RawValue>, key: &str, expected: &str) -> Value {
    json!({
        "expected":expected, "code":"invalid_type", "path":[key],
        "message":type_message(expected, input)
    })
}

fn text(input: Option<&RawValue>) -> Option<String> {
    let raw = input?.get();
    raw.starts_with('"')
        .then(|| serde_json::from_str(raw).ok())
        .flatten()
}

// Zod applies the length check to any object with a length property, even
// after reporting the type issue. The comparison coerces length as JS does.
fn short_method(raw: &RawValue) -> Option<(&'static str, &'static str)> {
    let source = raw.get();
    if source.starts_with('[') && source[1..].trim_start().starts_with(']') {
        return Some(("array", "Too small: expected array to have >=1 items"));
    }
    if !source.starts_with('{') {
        return None;
    }
    let fields: std::collections::HashMap<String, &RawValue> = serde_json::from_str(source).ok()?;
    let length = fields.get("length")?;
    let enough = match length.get() {
        "true" => true,
        s if s.starts_with('"') => text(Some(length))?
            .trim()
            .parse::<f64>()
            .is_ok_and(|n| n >= 1.0),
        s => s.parse::<f64>().is_ok_and(|n| n >= 1.0),
    };
    (!enough).then_some(("unknown", "Too small: expected unknown to be >=1"))
}

fn string(input: Option<&RawValue>, key: &str, issues: &mut Vec<Value>) -> String {
    let Some(value) = text(input) else {
        issues.push(wrong_type(input, key, "string"));
        if key == "method"
            && let Some((origin, message)) = input.and_then(short_method)
        {
            issues.push(json!({
                "origin":origin, "code":"too_small", "minimum":1, "inclusive":true,
                "path":[key], "message":message
            }));
        }
        return String::new();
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

fn integer(input: Option<&RawValue>, key: &str, issues: &mut Vec<Value>) -> u64 {
    let Some(value) = input.and_then(|v| v.get().parse::<f64>().ok()) else {
        issues.push(wrong_type(input, key, "number"));
        return 0;
    };
    if !value.is_finite() {
        let received = if value.is_sign_positive() {
            "Infinity"
        } else {
            "-Infinity"
        };
        issues.push(json!({
            "expected":"number", "code":"invalid_type", "received":received, "path":[key],
            "message":format!("Invalid input: expected number, received {received}")
        }));
        return 0;
    }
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
