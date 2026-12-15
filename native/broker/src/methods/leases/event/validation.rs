//! WorkerEventSubmitParamsSchema accepts a wider set than WorkerEventSchema.
//! The former is a wire error. The latter is a durable rejected acknowledgement.
use super::*;
use std::sync::LazyLock;

pub(super) fn request(raw: &(impl RequestParams + ?Sized)) -> MethodResult {
    let schema = params::schema("worker.event.submit");
    let mut input = raw.decode()?;
    let mut issues = Vec::new();
    if !input.is_object() {
        params::validate(schema, Some(&input), &mut Vec::new(), &mut issues);
        return Err(crate::methods::invalid(&issues));
    }
    if let Some(id) = input["eventId"].as_str() {
        input["eventId"] = store::coordination_write::trim(id).into();
    }
    let mut out = jsjson::Document(json!({}));
    for (name, rule) in schema["properties"].as_object().expect("B2 event schema") {
        let v = input.get(name);
        if v.is_none() && !array(&schema["required"]).iter().any(|k| k == name) {
            if let Some(default) = rule.get("default") {
                out[name] = default.clone();
            }
            continue;
        }
        let mut path = vec![json!(name)];
        if name == "structuredFacts" {
            // z.record(string, unknown) ignores __proto__, retains arbitrary data.
            if let Some(fields) = input[name].as_object_mut() {
                if let Some(old) = fields.shift_remove("__proto__") {
                    jsjson::discard(old);
                }
                out[name] = input[name].take();
            } else {
                let received = match input[name] {
                    Value::Null => "null",
                    Value::Bool(_) => "boolean",
                    Value::String(_) => "string",
                    Value::Number(_) => "number",
                    _ => "array",
                };
                issues.push(
                    json!({"expected":"record","code":"invalid_type","path":path,
                    "message":format!("Invalid input: expected record, received {received}")}),
                );
            }
            continue;
        }
        out[name] = params::validate(rule, v, &mut path, &mut issues);
    }
    if !issues.is_empty() {
        return Err(crate::methods::invalid(&issues));
    }
    Ok(out.into_value())
}

pub(super) fn semantics(p: &Value) -> Option<&'static str> {
    let checkpoint = p.get("checkpointCorrelationId").is_some();
    match text(&p["kind"]) {
        "DECISION_REQUEST"
            if p["interventionRequired"] != true || p["continuation"] != "awaiting-response" =>
        {
            Some("DECISION_REQUEST requires --intervention and continuation awaiting-response")
        }
        "CHECKPOINT" if !checkpoint => Some("CHECKPOINT requires checkpointCorrelationId"),
        "CHECKPOINT" => None,
        _ if checkpoint => Some("checkpointCorrelationId is only valid for CHECKPOINT"),
        _ => None,
    }
}

// Reparse durable receipt.result rather than forwarding arbitrary extension fields.
pub(super) fn ack(input: &Value) -> MethodResult {
    static ACK: LazyLock<Value> = LazyLock::new(|| {
        let id = json!({"type":"string","minLength":1,"maxLength":256});
        let positive =
            json!({"type":"integer","exclusiveMinimum":0,"maximum":jsjson::MAX_SAFE_INTEGER});
        json!({"type":"object","properties":{
            "code":{"type":"string","enum":["accepted","rejected","duplicate","superseded"]},
            "eventId":id, "sequence":positive, "expectedSequence":positive,
            "sequenceGap":{"type":"object","properties":{"expected":positive,"received":positive},
               "required":["expected","received"]},
            "supersededEventIds":{"type":"array","items":id},
            "errorCode":{"type":"string","minLength":1,"maxLength":128},
            "message":{"type":"string","minLength":1,"maxLength":1024}
        },"required":["code","eventId"]})
    });
    let mut issues = Vec::new();
    let result = params::validate(&ACK, Some(input), &mut Vec::new(), &mut issues);
    if !issues.is_empty() {
        return Err(crate::methods::invalid(&issues));
    }
    Ok(result)
}

type Issue = (&'static str, String);
fn invalid(message: impl Into<String>) -> Issue {
    ("INVALID_EVENT", message.into())
}
fn too_big(message: impl Into<String>) -> Issue {
    ("FIELD_LIMIT_EXCEEDED", message.into())
}
fn check_field(path: &str, value: &str, max: usize, allow_empty: bool) -> Option<Issue> {
    if !allow_empty && value.is_empty() {
        return Some(invalid(format!(
            "{path}: Too small: expected string to have >=1 characters"
        )));
    }
    (zod_len(value) > max).then(|| {
        too_big(format!(
            "{path}: Too big: expected string to have <={max} characters"
        ))
    })
}

fn structured(facts: &Value) -> Option<Issue> {
    let fields = facts.as_object()?;
    for (key, value) in fields {
        let path = format!("structuredFacts.{key}");
        if !(1..=128).contains(&zod_len(key)) {
            return Some(invalid(format!("{path}: Invalid key in record")));
        }
        // FactValueSchema is a union. An invalid element type or an overlong
        // array fails the whole branch, unlike a length refinement on a string.
        if let Some(elements) = value.as_array() {
            if elements.len() > 32 || elements.iter().any(|v| v.is_array() || v.is_object()) {
                return Some(invalid(format!("{path}: Invalid input")));
            }
            for (i, element) in elements.iter().enumerate() {
                if let Some(issue) = check_field(&format!("{path}.{i}"), text(element), 512, true) {
                    return Some(issue);
                }
            }
        } else if value.is_object() {
            return Some(invalid(format!("{path}: Invalid input")));
        } else if let Some(issue) = check_field(&path, text(value), 1024, true) {
            return Some(issue);
        }
    }
    (fields.len() > 32).then(|| invalid("structuredFacts: structuredFacts exceeds 32 entries"))
}

pub(super) fn event(e: &Value, bytes: usize) -> Option<Issue> {
    if bytes > 16_384 {
        return Some((
            "PAYLOAD_LIMIT_EXCEEDED",
            format!("event payload is {bytes} bytes; limit is 16384 bytes"),
        ));
    }
    if e["sequence"]
        .as_u64()
        .is_some_and(|n| n > jsjson::MAX_SAFE_INTEGER)
    {
        return Some(too_big(
            "sequence: Too big: expected int to be <=9007199254740991",
        ));
    }
    if let Some(issue) = check_field("summary", text(&e["summary"]), 1024, false)
        .or_else(|| structured(&e["structuredFacts"]))
    {
        return Some(issue);
    }
    for field in ["evidenceRefs", "changedAssumptions"] {
        let items = array(&e[field]);
        if items.len() > 16 {
            return Some(too_big(format!(
                "{field}: Too big: expected array to have <=16 items"
            )));
        }
        for (i, item) in items.iter().enumerate() {
            if let Some(issue) = check_field(&format!("{field}.{i}"), text(item), 512, false) {
                return Some(issue);
            }
        }
    }
    check_field(
        "recommendedAction",
        e.get("recommendedAction")?.as_str()?,
        1024,
        false,
    )
}
