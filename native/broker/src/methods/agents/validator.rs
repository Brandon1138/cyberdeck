use super::params::validate;
use serde_json::{Value, json};

fn aborted(issues: &[Value]) -> bool {
    issues.iter().any(|e| {
        matches!(
            e["code"].as_str(),
            Some("invalid_type" | "invalid_value" | "unrecognized_keys" | "invalid_union")
        )
    })
}
pub(super) fn control(p: &Value, issues: &mut Vec<Value>) {
    if aborted(issues) {
        return;
    }
    let action = p["action"].as_str().unwrap_or_default();
    for key in match action {
        "redirect" => &["instruction"][..],
        "request_checkpoint" => &["correlationId"],
        "answer_modal" => &["fingerprint", "answer"],
        _ => &[],
    } {
        if p.get(*key).is_none() {
            issues.push(
                json!({"code":"custom","message":format!("{action} requires {key}"),"path":[key]}),
            );
        }
    }
}

pub(super) fn special(
    schema: &Value,
    input: Option<&Value>,
    path: &mut Vec<Value>,
    issues: &mut Vec<Value>,
) -> Option<Value> {
    let v = input.unwrap_or(&Value::Null);
    if let Some(choices) = schema["anyOf"]
        .as_array()
        .or_else(|| schema["oneOf"].as_array())
    {
        let mut errors = vec![];
        let mut continuing = vec![];
        for branch in choices {
            let mut failed = vec![];
            let parsed = validate(branch, input, &mut vec![], &mut failed);
            if failed.is_empty() {
                return Some(parsed);
            }
            if !aborted(&failed) {
                continuing.push((parsed, failed.clone()));
            }
            errors.push(failed);
        }
        if continuing.len() == 1 {
            let (parsed, failed) = continuing.pop().expect("one variant");
            for mut issue in failed {
                let mut full = path.clone();
                full.extend(issue["path"].as_array().into_iter().flatten().cloned());
                issue["path"] = full.into();
                issues.push(issue);
            }
            return Some(parsed);
        }
        issues.push(
            json!({"code":"invalid_union","errors":errors,"path":path,"message":"Invalid input"}),
        );
        return Some(Value::Null);
    }
    if let Some(constant) = schema.get("const") {
        if v != constant {
            let printed = crate::jsjson::stringify(constant).expect("constant");
            issues.push(json!({"code":"invalid_value","values":[constant],"path":path,"message":format!("Invalid input: expected {printed}")}));
        }
        return Some(v.clone());
    }
    if schema == &json!({}) {
        let kind = if v.is_string() {
            "string"
        } else if v.is_object() {
            "object"
        } else if v.is_boolean() {
            "boolean"
        } else if v.is_number() {
            "number"
        } else if v.is_array() {
            "array"
        } else {
            "null"
        };
        issues.push(json!({"expected":"never","code":"invalid_type","path":path,"message":format!("Invalid input: expected never, received {kind}")}));
        return Some(Value::Null);
    }
    if schema["type"] == "number"
        && let Some(n) = v.as_f64()
    {
        if n <= 0.0 {
            issues.push(json!({"origin":"number","code":"too_small","minimum":0,"inclusive":false,"path":path,"message":"Too small: expected number to be >0"}));
        }
        if schema["exclusiveMaximum"] == 1 && n >= 1.0 {
            issues.push(json!({"origin":"number","code":"too_big","maximum":1,"inclusive":false,"path":path,"message":"Too big: expected number to be <1"}));
        }
        return Some(v.clone());
    }
    if path.last().is_some_and(|k| k == "allocation")
        && v["unit"] == "percent"
        && v["amount"].as_f64().is_some_and(|n| n > 100.0)
    {
        let mut place = path.clone();
        place.push("amount".into());
        issues.push(json!({"code":"custom","path":place,"message":"percent budget allocation cannot exceed 100"}));
    }
    if let Some(s) = v.as_str() {
        let key = path
            .iter()
            .rev()
            .find_map(Value::as_str)
            .unwrap_or_default();
        let mut refuse =
            |message: &str| issues.push(json!({"code":"custom","path":path,"message":message}));
        match key {
            "projectRoot" if !s.starts_with('/') => refuse("projectRoot must be an absolute path"),
            "worktreePath" | "repositoryPath" | "writableRoots" if !s.starts_with('/') => {
                refuse("path must be absolute")
            }
            "branch" | "baseRef" => {
                let s = s.trim();
                if s.starts_with('-') {
                    refuse("ref must not start with '-'")
                }
                if s.chars()
                    .any(|c| c.is_whitespace() || "~^:?*[\\".contains(c))
                {
                    refuse("ref must not contain whitespace or git glob characters")
                }
                if s.contains("..") {
                    refuse("ref must not contain '..'")
                }
            }
            "path" if !path.iter().any(|k| k == "workspace") => (),
            "path"
                if s.contains(['\\', '\0'])
                    || s.split('/').any(|p| {
                        matches!(p, "" | "." | "..") || p.eq_ignore_ascii_case(".git")
                    }) =>
            {
                refuse("input must be a relative workspace file")
            }
            _ => (),
        }
    }
    None
}
