//! Zod issues in declaration order. Session objects strip extensions, worker commands are strict.
use super::{MethodResult, RpcError, jsjson, json, text};
use crate::{
    methods::{RequestParams, invalid},
    projection::sessions::valid_uuid,
};
use serde_json::Value;

pub(super) fn space(c: char) -> bool {
    c == '\u{feff}' || c.is_whitespace() && c != '\u{85}'
}

fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

struct Fields<'a> {
    input: &'a Value,
    issues: Vec<Value>,
    out: Value,
}
impl Fields<'_> {
    fn wrong(&mut self, field: &str, ty: &str) {
        let got = received(self.input.get(field));
        self.issues
            .push(json!({"expected":ty,"code":"invalid_type","path":[field],
            "message":format!("Invalid input: expected {ty}, received {got}")}));
    }
    fn string(&mut self, key: &str, min: usize, trim_max: Option<usize>) {
        let Some(s) = self.input[key].as_str() else {
            self.wrong(key, "string");
            return;
        };
        let s = if trim_max.is_some() {
            s.trim_matches(space)
        } else {
            s
        };
        if matches!(key, "sessionId" | "workerId") && !valid_uuid(s) {
            self.issues.push(
                json!({"origin":"string","code":"invalid_format","format":"uuid",
                "pattern":jsjson::UUID_PATTERN,"path":[key],"message":"Invalid UUID"}),
            );
        } else if min > 0 && s.is_empty() {
            self.issues.push(json!({"origin":"string","code":"too_small","minimum":1,
                "inclusive":true,"path":[key],"message":"Too small: expected string to have >=1 characters"}));
        } else if let Some(max) = trim_max
            && crate::store::coordination_write::zod_len(s) > max
        {
            self.issues.push(json!({"origin":"string","code":"too_big","maximum":max,
                "inclusive":true,"path":[key],"message":format!("Too big: expected string to have <={max} characters")}));
        }
        self.out[key] = s.into();
    }
    fn positive(&mut self, key: &str, integer: bool) {
        let Some(n) = self.input[key].as_f64() else {
            self.wrong(key, "number");
            return;
        };
        if integer && n.fract() != 0.0 {
            self.issues.push(
                json!({"expected":"int","format":"safeint","code":"invalid_type","path":[key],
                "message":"Invalid input: expected int, received number"}),
            );
            return;
        }
        let safe = jsjson::MAX_SAFE_INTEGER as i64;
        if integer && n.abs() > safe as f64 {
            let big = n > 0.;
            let bound = if big { "maximum" } else { "minimum" };
            self.issues.push(json!({"code":if big{"too_big"}else{"too_small"},(bound):if big{safe}else{-safe},
                "note":"Integers must be within the safe integer range.","origin":"int","inclusive":true,"path":[key],
                "message":if big{"Too big: expected int to be <=9007199254740991"}else{"Too small: expected int to be >=-9007199254740991"}}));
        }
        if n <= 0.0 {
            self.issues.push(
                json!({"origin":"number","code":"too_small","minimum":0,"inclusive":false,
                "path":[key],"message":"Too small: expected number to be >0"}),
            );
        }
        self.out[key] = jsjson::number(n);
    }
    fn command(&mut self) -> Result<(), RpcError> {
        let action = text(&self.input["action"]);
        if !matches!(action, "stop" | "extend-budget" | "reduce-budget") {
            return Err(invalid(&[
                json!({"code":"invalid_union","errors":[],"note":"No matching discriminator",
                "discriminator":"action","options":["stop","extend-budget","reduce-budget"],"path":["action"],
                "message":"Invalid discriminator value. Expected 'stop' | 'extend-budget' | 'reduce-budget'"}),
            ]));
        }
        self.out["action"] = action.into();
        if self.input["schemaVersion"].as_f64() != Some(1.0) {
            self.issues.push(
                json!({"code":"invalid_value","values":[1],"path":["schemaVersion"],
                "message":"Invalid input: expected 1"}),
            );
        }
        self.string("workerId", 0, None);
        self.string("reason", 1, Some(500));
        self.string("mutationId", 1, Some(200));
        if action != "stop" {
            self.positive("amount", false);
            self.positive("expectedRevision", true);
        }
        let extra: Vec<_> = self
            .input
            .as_object()
            .expect("checked object")
            .keys()
            .filter(|k| match k.as_str() {
                "schemaVersion" | "workerId" | "action" | "reason" | "mutationId" => false,
                "amount" | "expectedRevision" => action == "stop",
                _ => true,
            })
            .collect();
        if !extra.is_empty() {
            let label = if extra.len() == 1 { "key" } else { "keys" };
            let keys = extra
                .iter()
                .map(|k| format!("\"{k}\""))
                .collect::<Vec<_>>()
                .join(", ");
            self.issues
                .push(json!({"code":"unrecognized_keys","keys":extra,"path":[],
                "message":format!("Unrecognized {label}: {keys}")}));
        }
        Ok(())
    }
}
pub(super) fn parse(method: &str, raw: &(impl RequestParams + ?Sized)) -> MethodResult {
    let input = raw.decode()?;
    if !input.is_object() {
        let message = format!(
            "Invalid input: expected object, received {}",
            received(Some(&input))
        );
        let issue = if method == "local.worker.v1.command" {
            json!({"code":"invalid_type","expected":"object","path":[],"message":message})
        } else {
            json!({"expected":"object","code":"invalid_type","path":[],"message":message})
        };
        return Err(invalid(&[issue]));
    }
    let mut fields = Fields {
        input: &input,
        issues: Vec::new(),
        out: json!({}),
    };
    match method {
        "fleet.reattach" => fields.string("detachIdentity", 1, Some(200)),
        "local.worker.v1.command" => fields.command()?,
        "modal.answers" => {
            fields.string("root", 1, None);
            if let Some(enabled) = input.get("enabled") {
                if enabled.is_boolean() {
                    fields.out["enabled"] = enabled.clone()
                } else {
                    fields.wrong("enabled", "boolean")
                }
            }
        }
        _ => {
            fields.string("sessionId", 0, None);
            match method {
                "session.attach" | "session.watch" if input.get("detachIdentity").is_some() => {
                    fields.string("detachIdentity", 1, Some(200))
                }
                "session.send" => fields.string("data", 0, None),
                "session.submit"
                    if input.get("expectedGeneration").is_some()
                        || input.get("readyMessage").is_some() =>
                {
                    fields.positive("expectedGeneration", true);
                    fields.string("readyMessage", 1, None);
                }
                "session.submit" => fields.string("message", 1, None),
                _ => (),
            }
        }
    }
    if fields.issues.is_empty() {
        Ok(fields.out)
    } else {
        Err(invalid(&fields.issues))
    }
}
