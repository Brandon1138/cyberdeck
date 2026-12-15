//! Ordered Zod inputs for immutable artifacts, workflow and attention evidence.
//! R2's wire::normalize is private. Keep this subset local until integration.
use super::*;
static RECORDS: LazyLock<Value> = LazyLock::new(|| {
    jsjson::parse(include_str!("../../projection/agents/records.json")).expect("R3b schemas")
});
static ATTENTION: LazyLock<Value> =
    LazyLock::new(|| jsjson::parse(include_str!("attention.json")).expect("attention schema"));
static ADOPTION: LazyLock<Value> =
    LazyLock::new(|| jsjson::parse(include_str!("adoption.json")).expect("adoption schema"));
pub(super) fn parse(name: &str, v: &Value) -> Result<Value> {
    let schema = if name == "attention" {
        &*ATTENTION
    } else if name == "adoption" {
        &*ADOPTION
    } else {
        &RECORDS[name]
    };
    normalize(schema, v, "", name)
        .ok_or_else(|| diagnostic("STORE_CORRUPT", format!("Invalid {name} record")))
}
fn normalize(s: &Value, v: &Value, key: &str, name: &str) -> Option<Value> {
    if let Some(alts) = s.get("anyOf").or_else(|| s.get("oneOf")) {
        return alts
            .as_array()?
            .iter()
            .find_map(|a| normalize(a, v, key, name));
    }
    if s.get("const").is_some_and(|c| c != v)
        || s.get("enum").is_some_and(|_| !list(s, "enum").contains(v))
    {
        return None;
    }
    match s["type"].as_str()? {
        "object" => {
            let input = v.as_object()?;
            let props = s["properties"].as_object()?;
            if s["additionalProperties"] == false && input.keys().any(|k| !props.contains_key(k)) {
                return None;
            }
            let mut out = json!({});
            for (k, field) in props {
                if let Some(child) = v.get(k).or_else(|| field.get("default")) {
                    out[k] = normalize(field, child, k, name)?
                } else if list(s, "required").iter().any(|f| f == k) {
                    return None;
                }
            }
            Some(out)
        }
        "array" => {
            let a = v.as_array()?;
            if a.len() < number(s, "minItems") as usize
                || s["maxItems"].as_u64().is_some_and(|n| a.len() > n as usize)
            {
                return None;
            }
            Some(Value::Array(
                a.iter()
                    .map(|x| normalize(&s["items"], x, key, name))
                    .collect::<Option<_>>()?,
            ))
        }
        "string" => {
            let mut text = v.as_str()?;
            if matches!(key, "objective" | "nextAction" | "cancelReason")
                || (matches!(name, "run" | "message") && matches!(key, "name" | "text"))
            {
                text = wire::trim(text)
            }
            let len = jsjson::utf16_len(text) as u64;
            if len < number(s, "minLength")
                || s["maxLength"].as_u64().is_some_and(|m| len > m)
                || (key == "path" && !text.starts_with('/'))
                || (s["format"] == "uuid" && !wire::uuid(text))
                || (s["format"] == "date-time"
                    && (!text.ends_with('Z')
                        || text.len() < 20
                        || time::OffsetDateTime::parse(
                            text,
                            &time::format_description::well_known::Rfc3339,
                        )
                        .is_err()))
                || (s["pattern"] == "^[a-f0-9]{64}$" && !archive::digest_string(v))
            {
                return None;
            }
            Some(text.into())
        }
        "integer" | "number" => {
            let n = jsjson::js_number_to_index(v)?;
            if s["minimum"].as_u64().is_some_and(|b| n < b)
                || s["exclusiveMinimum"].as_u64().is_some_and(|b| n <= b)
                || s["maximum"].as_u64().is_some_and(|b| n > b)
            {
                return None;
            }
            Some(n.into())
        }
        "boolean" if v.is_boolean() => Some(v.clone()),
        _ => None,
    }
}
