//! Handler schemas in TS declaration order. The exact Zod issue array,
//! including object field order and indentation, is the RPC error message.
use crate::jsjson;
use crate::methods::{RequestParams, invalid};
use crate::{projection::sessions::valid_uuid, protocol::RpcError};
use serde_json::{Value, json};

use jsjson::UUID_PATTERN;
const SAFE: i64 = jsjson::MAX_SAFE_INTEGER as i64;

pub enum Schema {
    Session,
    Snapshot,
    Thread,
    Changes,
    Activity,
    ActivitySession,
    Fleet,
    Local,
    Reattach,
}

#[derive(Default)]
pub struct Params {
    pub id: String,
    pub after: u64,
    pub limit: usize,
    pub version: Option<String>,
    pub timing: bool,
}

pub(super) fn wrong_type(path: Option<&str>, expected: &str, value: Option<&Value>) -> Value {
    let received = match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Number(_)) => "number",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    };
    json!({"expected":expected,"code":"invalid_type","path":path.as_slice(),
        "message":format!("Invalid input: expected {expected}, received {received}")})
}

struct Check {
    input: jsjson::Document,
    issues: Vec<Value>,
}
impl Check {
    fn string(&mut self, key: &str) -> String {
        if let Some(s) = self.input[key].as_str() {
            return s.into();
        }
        self.issues
            .push(wrong_type(Some(key), "string", self.input.get(key)));
        String::new()
    }
    fn uuid(&mut self, key: &str) -> String {
        let s = self.string(key);
        if self.input[key].is_string() && !valid_uuid(&s) {
            self.issues.push(
                json!({"origin":"string","code":"invalid_format","format":"uuid",
                "pattern":UUID_PATTERN,"path":[key],"message":"Invalid UUID"}),
            );
        }
        s
    }
    fn strict(&mut self, allowed: &[&str]) {
        let keys: Vec<_> = self
            .input
            .as_object()
            .into_iter()
            .flat_map(|o| o.keys())
            .filter(|k| !allowed.contains(&k.as_str()))
            .map(String::as_str)
            .collect();
        if keys.is_empty() {
            return;
        }
        let extra = keys
            .iter()
            .map(|k| format!("\"{k}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let label = if keys.len() == 1 { "key" } else { "keys" };
        self.issues
            .push(json!({"code":"unrecognized_keys","keys":keys,"path":[],
            "message":format!("Unrecognized {label}: {extra}")}));
    }
    fn integer(
        &mut self,
        key: &str,
        default: u64,
        min: u64,
        inclusive: bool,
        max: Option<u64>,
    ) -> u64 {
        let Some(v) = self.input.get(key) else {
            return default;
        };
        let Some(n) = v.as_f64() else {
            self.issues.push(wrong_type(Some(key), "number", Some(v)));
            return 0;
        };
        if n.fract() != 0.0 {
            self.issues.push(
                json!({"expected":"int","format":"safeint","code":"invalid_type","path":[key],
                "message":"Invalid input: expected int, received number"}),
            );
            return 0;
        }
        if n.abs() > SAFE as f64 {
            let big = n > 0.0;
            let name = if big { "maximum" } else { "minimum" };
            self.issues.push(json!({
                "code":if big{"too_big"}else{"too_small"}, (name):if big{SAFE}else{-SAFE},
                "note":"Integers must be within the safe integer range.", "origin":"int","inclusive":true,"path":[key],
                "message":if big{"Too big: expected int to be <=9007199254740991"}else{"Too small: expected int to be >=-9007199254740991"}
            }));
        }
        if n < (min as f64) || n == min as f64 && !inclusive {
            let op = if inclusive { ">=" } else { ">" };
            self.issues.push(
                json!({"origin":"number","code":"too_small","minimum":min,"inclusive":inclusive,
                "path":[key],"message":format!("Too small: expected number to be {op}{min}")}),
            );
        }
        if let Some(max) = max
            && n > max as f64
        {
            self.issues.push(
                json!({"origin":"number","code":"too_big","maximum":max,"inclusive":true,
                "path":[key],"message":format!("Too big: expected number to be <={max}")}),
            );
        }
        n as u64
    }
}

impl Schema {
    pub fn parse(self, raw: &(impl RequestParams + ?Sized)) -> Result<Params, RpcError> {
        let input = raw.decode()?;
        if !input.is_object() {
            return Err(invalid(&[wrong_type(None, "object", Some(&input))]));
        }
        let mut check = Check {
            input,
            issues: Vec::new(),
        };
        let mut p = Params::default();
        match self {
            Self::Session | Self::Snapshot => {
                p.id = check.uuid("sessionId");
                if matches!(self, Self::Snapshot) {
                    check.strict(&["sessionId"])
                }
            }
            Self::Thread | Self::Changes => {
                let single = matches!(self, Self::Thread);
                if single {
                    p.id = check.uuid("sessionId")
                }
                p.after = check.integer("afterCursor", 0, 0, true, None);
                let (default, max) = if single { (200, 1000) } else { (500, 2000) };
                p.limit = check.integer("limit", default, 0, false, Some(max)) as usize;
            }
            Self::Activity | Self::ActivitySession => {
                let session = matches!(self, Self::ActivitySession);
                if !session {
                    p.id = check.uuid("runId")
                }
                p.after = check.integer("afterSequence", 0, 0, true, None);
                p.limit = check.integer("limit", 100, 1, true, Some(1000)) as usize;
                if session {
                    p.id = check.uuid("sessionId")
                }
                check.strict(&[
                    if session { "sessionId" } else { "runId" },
                    "afterSequence",
                    "limit",
                ]);
            }
            Self::Fleet => {
                if check.input.get("version").is_some() {
                    p.version = Some(check.string("version"))
                }
                if let Some(v) = check.input.get("includeTiming") {
                    if let Some(t) = v.as_bool() {
                        p.timing = t
                    } else {
                        check
                            .issues
                            .push(wrong_type(Some("includeTiming"), "boolean", Some(v)))
                    }
                }
            }
            Self::Local => {
                if check.input["schemaVersion"].as_f64() != Some(1.0) {
                    check.issues.push(
                        json!({"code":"invalid_value","values":[1],"path":["schemaVersion"],
                        "message":"Invalid input: expected 1"}),
                    )
                }
                check.strict(&["schemaVersion"]);
            }
            Self::Reattach => {
                let key = "detachIdentity";
                p.id = check
                    .string(key)
                    .trim_matches(|c: char| c == '\u{feff}' || c.is_whitespace() && c != '\u{85}')
                    .into();
                if check.input[key].is_string() {
                    let len = jsjson::utf16_len(&p.id);
                    if !(1..=200).contains(&len) {
                        let small = len < 1;
                        let bound = if small { "minimum" } else { "maximum" };
                        check.issues.push(json!({"origin":"string","code":if small{"too_small"}else{"too_big"},
                            (bound):if small{1}else{200},"inclusive":true,"path":[key],
                            "message":if small{"Too small: expected string to have >=1 characters"}else{"Too big: expected string to have <=200 characters"}}));
                    }
                }
            }
        }
        if check.issues.is_empty() {
            Ok(p)
        } else {
            Err(invalid(&check.issues))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::value::RawValue;

    #[test]
    fn reattach_counts_utf16_units_and_ignores_nested_extensions() {
        let raw = RawValue::from_string(format!(
            r#"{{"detachIdentity":"{}\ud800","ignored":{}0{}}}"#,
            "a".repeat(199),
            "[".repeat(4096),
            "]".repeat(4096)
        ))
        .unwrap();
        let id = Schema::Reattach.parse(raw.as_ref()).unwrap().id;
        assert_eq!(jsjson::utf16_len(&id), 200);
        assert!(
            jsjson::stringify(&json!(id))
                .unwrap()
                .ends_with(r#"\ud800""#)
        );
    }
}
