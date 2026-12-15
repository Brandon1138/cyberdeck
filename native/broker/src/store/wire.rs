//! Zod input schemas, generated with write-store-fixtures.ts. The subset
//! emitted by the generator is deliberately small. Zod object order, defaults,
//! stripping and strict objects are all significant for persisted hashes.
use super::{Result, corrupt, list, number, require, string};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

static SCHEMAS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("schemas.json")).expect("compiled store schemas")
});

pub(super) fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}
pub(super) fn trim(s: &str) -> &str {
    s.trim_matches(js_space)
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

pub(super) fn millis(s: &str) -> Option<i64> {
    let parsed = OffsetDateTime::parse(s, &Rfc3339).ok()?;
    Some(parsed.unix_timestamp_nanos().div_euclid(1_000_000) as i64)
}

fn timestamp(s: &str, offset: bool) -> bool {
    let b = s.as_bytes();
    b.len() >= 20
        && b[10] == b'T'
        && b[16] == b':'
        && b[17] < b'6'
        && (s.ends_with('Z') || (offset && matches!(b[b.len() - 6], b'+' | b'-')))
        && millis(s).is_some()
}

pub(super) fn parse(name: &str, input: &Value) -> Result<Value> {
    let schema = SCHEMAS.get(name).ok_or_else(corrupt)?;
    normalize(schema, input, "")
}

fn normalize(schema: &Value, value: &Value, key: &str) -> Result<Value> {
    if let Some(alts) = schema.get("oneOf").or_else(|| schema.get("anyOf")) {
        return alts
            .as_array()
            .ok_or_else(corrupt)?
            .iter()
            .find_map(|s| normalize(s, value, key).ok())
            .ok_or_else(corrupt);
    }
    let ty = &schema["type"];
    let result = match ty.as_str().or_else(|| ty[0].as_str()) {
        _ if value.is_null() && list(schema, "type").iter().any(|t| t == "null") => Value::Null,
        Some("object") => object(schema, value, key)?,
        Some("array") => {
            let items = value.as_array().ok_or_else(corrupt)?;
            require(
                items.len() as u64 >= number(schema, "minItems")
                    && schema["maxItems"]
                        .as_u64()
                        .is_none_or(|n| items.len() as u64 <= n),
            )?;
            Value::Array(
                items
                    .iter()
                    .filter(|item| key != "capabilities" || **item != "worker.start.cursor")
                    .map(|item| normalize(&schema["items"], item, key))
                    .collect::<Result<_>>()?,
            )
        }
        Some("string") => {
            let mut s = value.as_str().ok_or_else(corrupt)?;
            if schema["x-trim"] == true {
                s = trim(s);
            }
            if schema.get("maxLength").is_some() || schema.get("minLength").is_some() {
                let len = s.encode_utf16().count() as u64;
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
                (ty != "integer" || f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0)
                    && schema["minimum"].as_f64().is_none_or(|v| f >= v)
                    && schema["maximum"].as_f64().is_none_or(|v| f <= v)
                    && schema["exclusiveMinimum"].as_f64().is_none_or(|v| f > v)
                    && schema["exclusiveMaximum"].as_f64().is_none_or(|v| f < v),
            )?;
            if f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 {
                Value::from(f as i64)
            } else {
                value.clone()
            }
        }
        Some("null") if value.is_null() => Value::Null,
        Some("boolean") if value.is_boolean() => value.clone(),
        None if schema.as_object().is_some_and(Map::is_empty) => value.clone(),
        _ => return Err(corrupt()),
    };
    require(
        schema.get("const").is_none_or(|v| v == &result)
            && (schema.get("enum").is_none() || list(schema, "enum").contains(&result)),
    )?;
    Ok(result)
}

fn object(schema: &Value, input: &Value, key: &str) -> Result<Value> {
    let fields = input.as_object().ok_or_else(corrupt)?;
    let mut result = Map::new();
    if let Some(properties) = schema["properties"].as_object() {
        for (name, rule) in properties {
            if let Some(value) = fields.get(name) {
                result.insert(name.clone(), normalize(rule, value, name)?);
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
        let row = Value::Object(result);
        refine(&row, key)?;
        return Ok(row);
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
            normalize(rule, &Value::from(name.as_str()), "")?;
        }
        result.insert(
            name.to_owned(),
            normalize(&schema["additionalProperties"], value, "")?,
        );
    }
    Ok(Value::Object(result))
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

fn array_key(s: &str) -> u32 {
    if s.starts_with('0') && s.len() > 1 || !s.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return u32::MAX;
    }
    s.parse().unwrap_or(u32::MAX)
}

// serde_json's shortest decimal formatter rounds ties to even, like V8.
// Rust's Display can choose a different last digit for the same f64.
fn write_number(buf: &mut String, number: &serde_json::Number) -> Result<()> {
    let f = number.as_f64().ok_or_else(corrupt)?;
    if f == 0.0 {
        buf.push('0');
        return Ok(());
    }
    if f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 {
        buf.push_str(&(f as i64).to_string());
        return Ok(());
    }
    if f.is_sign_negative() {
        buf.push('-');
    }
    let shortest = serde_json::to_string(&f.abs())?;
    let Some((mantissa, exponent)) = shortest.split_once('e') else {
        buf.push_str(shortest.strip_suffix(".0").unwrap_or(&shortest));
        return Ok(());
    };
    let exponent: i32 = exponent.parse().map_err(|_| corrupt())?;
    if !(-6..21).contains(&exponent) {
        buf.push_str(mantissa);
        buf.push('e');
        if exponent > 0 {
            buf.push('+');
        }
        buf.push_str(&exponent.to_string());
    } else {
        let digits = mantissa.replace('.', "");
        if exponent < 0 {
            buf.push_str("0.");
            buf.extend(std::iter::repeat_n('0', (-1 - exponent) as usize));
            buf.push_str(&digits);
        } else {
            let point = exponent as usize + 1;
            buf.push_str(&digits[..point.min(digits.len())]);
            buf.extend(std::iter::repeat_n('0', point.saturating_sub(digits.len())));
            if point < digits.len() {
                buf.push('.');
                buf.push_str(&digits[point..]);
            }
        }
    }
    Ok(())
}

/// ECMAScript enumerates integer keys first and uses fixed-point notation
/// for absolute values in [1e-6, 1e21). Preserve insertion order otherwise.
pub fn stringify(row: &Value) -> Result<String> {
    fn write(buf: &mut String, v: &Value) -> Result<()> {
        match v {
            Value::Object(object) => {
                buf.push('{');
                let mut fields: Vec<_> = object.iter().collect();
                if fields.iter().any(|(k, _)| array_key(k) != u32::MAX) {
                    fields.sort_by_key(|(k, _)| array_key(k));
                }
                for (i, (k, item)) in fields.into_iter().enumerate() {
                    if i > 0 {
                        buf.push(',');
                    }
                    buf.push_str(&serde_json::to_string(k)?);
                    buf.push(':');
                    write(buf, item)?;
                }
                buf.push('}');
            }
            Value::Array(items) => {
                buf.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        buf.push(',');
                    }
                    write(buf, item)?;
                }
                buf.push(']');
            }
            Value::Number(n) => write_number(buf, n)?,
            _ => buf.push_str(&serde_json::to_string(v)?),
        }
        Ok(())
    }
    let mut buf = String::new();
    write(&mut buf, row)?;
    Ok(buf)
}
