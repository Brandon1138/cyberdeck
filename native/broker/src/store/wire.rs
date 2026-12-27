//! Zod input schemas, generated with write-store-fixtures.ts. The subset
//! emitted by the generator is deliberately small. Zod object order, defaults,
//! stripping and strict objects are all significant for persisted hashes.
mod diagnostics;
use super::{Result, corrupt, list, number, require, string};
pub(super) use diagnostics::diagnostics;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

static SCHEMAS: LazyLock<Value> = LazyLock::new(|| {
    crate::jsjson::parse(include_str!("schemas.json")).expect("compiled store schemas")
});

pub(super) fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}
pub(super) fn trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

// Zod string bounds count Unicode code points. Each unpaired JS unit
// contributes one error item, and a surrogate pair contributes one scalar.
pub(crate) fn zod_len(s: &str) -> usize {
    if s.is_ascii() {
        return s.len();
    }
    char::decode_utf16(crate::jsjson::utf16_units(s)).count()
}

pub(super) fn uuid(s: &str) -> bool {
    let b = s.as_bytes();
    s == "00000000-0000-0000-0000-000000000000"
        || s.eq_ignore_ascii_case("ffffffff-ffff-ffff-ffff-ffffffffffff")
        || (b.len() == 36
            && b.iter().enumerate().all(|(i, c)| {
                if [8, 13, 18, 23].contains(&i) {
                    *c == b'-'
                } else {
                    c.is_ascii_hexdigit()
                }
            })
            && (b'1'..=b'8').contains(&b[14])
            && b"89abAB".contains(&b[19]))
}

pub(super) use crate::jsjson::date_parse_ms as millis;

fn timestamp(s: &str, offset: bool) -> bool {
    let b = s.as_bytes();
    b.len() >= 20
        && b[10] == b'T'
        && b[16] == b':'
        && b[17] < b'6'
        && (s.ends_with('Z') || (offset && matches!(b[b.len() - 6], b'+' | b'-')))
        && OffsetDateTime::parse(s, &Rfc3339).is_ok()
}

pub(super) fn parse(name: &str, input: &Value) -> Result<Value> {
    let schema = SCHEMAS.get(name).ok_or_else(corrupt)?;
    normalize_inner(schema, input, "", matches!(name, "legacy" | "snapshot"))
}

fn normalize(schema: &Value, value: &Value, key: &str) -> Result<Value> {
    normalize_inner(schema, value, key, false)
}

fn normalize_inner(schema: &Value, value: &Value, key: &str, catalog: bool) -> Result<Value> {
    if let Some(alts) = schema.get("oneOf").or_else(|| schema.get("anyOf")) {
        return alts
            .as_array()
            .ok_or_else(corrupt)?
            .iter()
            .find_map(|s| normalize_inner(s, value, key, catalog).ok())
            .ok_or_else(corrupt);
    }
    let ty = &schema["type"];
    let result = match ty.as_str().or_else(|| ty[0].as_str()) {
        _ if value.is_null() && list(schema, "type").iter().any(|t| t == "null") => Value::Null,
        Some("object") => object(schema, value, key, catalog)?,
        Some("array") => {
            let items = value.as_array().ok_or_else(corrupt)?;
            require(
                items.len() as u64 >= number(schema, "minItems")
                    && schema["maxItems"]
                        .as_u64()
                        .is_none_or(|n| items.len() as u64 <= n),
            )?;
            // If a later child fails validation the partial array may
            // already own an arbitrarily deep receipt.result.
            let mut array = crate::jsjson::Document(Value::Array(Vec::with_capacity(items.len())));
            let out = array.as_array_mut().ok_or_else(corrupt)?;
            for item in items {
                if key != "capabilities" || *item != "worker.start.cursor" {
                    out.push(normalize_inner(&schema["items"], item, key, catalog)?);
                }
            }
            array.into_value()
        }
        Some("string") => {
            let mut s = value.as_str().ok_or_else(corrupt)?;
            if schema["x-trim"] == true {
                s = trim(s);
            }
            if schema.get("maxLength").is_some() || schema.get("minLength").is_some() {
                let len = zod_len(s) as u64;
                require(
                    len >= number(schema, "minLength")
                        && schema["maxLength"].as_u64().is_none_or(|n| len <= n),
                )?;
            }
            require(match schema["format"].as_str() {
                Some("uuid") => uuid(s),
                Some("starts_with") => s.starts_with('/'),
                Some("date-time") => timestamp(s, key == "grantedAt"),
                None => true,
                _ => false,
            })?;
            require(match schema["pattern"].as_str() {
                Some("^[a-f0-9]{64}$") => {
                    s.len() == 64
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                }
                Some("^\\/.*") => s.starts_with('/'),
                Some("^[a-z][a-z0-9-]*$") => {
                    s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                        && s.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                }
                None => true,
                _ => false,
            })?;
            if matches!(
                key,
                "projectRoot"
                    | "repositoryPath"
                    | "writableRoots"
                    | "imageAttachments"
                    | "dropBoxPath"
                    | "reportPath"
                    | "evidencePath"
                    | "tracePath"
                    | "managedHome"
            ) || key == "worktreePath" && schema.get("maxLength").is_none()
            {
                require(s.starts_with('/'))?;
            }
            if key == "quote" {
                require(!trim(s).is_empty())?;
            }
            Value::from(s)
        }
        Some("number" | "integer") => {
            let f = value.as_f64().ok_or_else(corrupt)?;
            require(
                (ty != "integer"
                    || f.fract() == 0.0 && f.abs() <= crate::jsjson::MAX_SAFE_INTEGER as f64)
                    && schema["minimum"].as_f64().is_none_or(|v| f >= v)
                    && schema["maximum"].as_f64().is_none_or(|v| f <= v)
                    && schema["exclusiveMinimum"].as_f64().is_none_or(|v| f > v)
                    && schema["exclusiveMaximum"].as_f64().is_none_or(|v| f < v),
            )?;
            crate::jsjson::number(f)
        }
        Some("null") if value.is_null() => Value::Null,
        Some("boolean") if value.is_boolean() => value.clone(),
        None if schema.as_object().is_some_and(Map::is_empty) => crate::jsjson::clone_value(value),
        _ => return Err(corrupt()),
    };
    require(
        schema.get("const").is_none_or(|v| v == &result)
            && (schema.get("enum").is_none() || list(schema, "enum").contains(&result)),
    )?;
    Ok(result)
}

fn object(schema: &Value, input: &Value, key: &str, catalog: bool) -> Result<Value> {
    let fields = input.as_object().ok_or_else(corrupt)?;
    // Preallocate only for declared properties, never for unknown input.
    let capacity = schema["properties"]
        .as_object()
        .map_or(0, |p| p.len().min(fields.len()));
    let mut row = crate::jsjson::Document(Value::Object(Map::with_capacity(capacity)));
    let result = row.as_object_mut().ok_or_else(corrupt)?;
    if let Some(properties) = schema["properties"].as_object() {
        for (name, rule) in properties {
            if let Some(value) = fields.get(name) {
                result.insert(name.clone(), normalize_inner(rule, value, name, catalog)?);
            } else if let Some(default) = rule.get("default") {
                result.insert(name.clone(), default.clone());
            } else if name == "executor" && properties.contains_key("childIds") {
                result.insert(name.clone(), "host".into());
            } else {
                require(!list(schema, "required").iter().any(|s| s == name))?;
            }
        }
        if schema["additionalProperties"] == false {
            require(fields.keys().all(|k| properties.contains_key(k)))?;
        }
        refine(&row, key)?;
        return Ok(row.into_value());
    }
    if key == "structuredFacts" {
        require(fields.len() <= 32)?;
    }
    if key == "cyberdeckEnv" {
        require(fields.len() <= 6)?;
    }
    for (name, value) in fields {
        if name == "__proto__" {
            continue;
        }
        if let Some(rule) = schema.get("propertyNames") {
            normalize_inner(rule, &Value::from(name.as_str()), "", catalog)?;
        }
        result.insert(
            name.to_owned(),
            normalize_inner(&schema["additionalProperties"], value, "", catalog)?,
        );
    }
    Ok(row.into_value())
}

// Non-structural domain refinements which are not representable in JSON Schema.
fn refine(row: &Value, key: &str) -> Result<()> {
    if row.get("familyId").is_some() {
        require(!uuid(string(row, "controllerId")?))?;
    }
    match key {
        "record" | "snapshot" => require(string(row, "cwd")?.starts_with('/'))?,
        "wake" => require(row.get("attentionEpoch").is_some() || number(row, "cursor") > 0)?,
        "allocation" if row["unit"] == "percent" => {
            require(row["amount"].as_f64().is_some_and(|n| n <= 100.0))?
        }
        "workspace" => {
            require(
                row["provisioning"] == "cyberdeck-provisioned" || row.get("worktreePath").is_some(),
            )?;
            for k in ["branch", "baseRef"] {
                let s = string(row, k)?;
                require(
                    !s.starts_with('-')
                        && !s.contains("..")
                        && !s.chars().any(|c| js_space(c) || "~^:?*[\\".contains(c)),
                )?;
            }
        }
        "selectedInputs" => {
            let path = string(row, "path")?;
            require(
                !path.contains(['\\', '\0'])
                    && path
                        .split('/')
                        .all(|p| !matches!(p, "" | "." | "..") && !p.eq_ignore_ascii_case(".git")),
            )?;
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn digest(body: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(body.as_ref()))
}
pub(super) fn line(row: &Value) -> Result<Vec<u8>> {
    let mut bytes = stringify(row)?.into_bytes();
    bytes.push(b'\n');
    Ok(bytes)
}

pub fn stringify(row: &Value) -> Result<String> {
    Ok(crate::jsjson::stringify(row)?)
}
