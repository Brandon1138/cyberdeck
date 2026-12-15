//! Acceptance and defaults from src/runtime-config.ts and src/config.ts.
//! Read only schema fields. Top-level and declaration extensions are stripped,
//! while strict subobjects reject any extra keys. Missing and null differ.
use crate::BrokerError;
use serde_json::{Map, Value, json, value::RawValue};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

pub(super) fn load(path: &Path) -> Result<Value, BrokerError> {
    let source = match fs::read(path) {
        Ok(source) => source,
        Err(error) if error.kind() == ErrorKind::NotFound => b"{}".to_vec(),
        Err(error) => return Err(error.into()),
    };
    let text = String::from_utf8_lossy(&source);
    serde_json::from_str::<&RawValue>(&text)
        .ok()
        .and_then(config)
        .ok_or_else(|| BrokerError::InvalidConfig(path.to_owned()))
}

enum Missing {
    Required,
    Optional,
    Default(Value),
}
use Missing::{Default, Optional, Required};
type Parser = fn(&RawValue) -> Option<Value>;
type Fields<'a> = HashMap<String, &'a RawValue>;

fn object(raw: &RawValue, strict: bool, rules: &[(&str, Missing, Parser)]) -> Option<Value> {
    let mut fields: Fields = serde_json::from_str(raw.get()).ok()?;
    let mut out = Map::new();
    for &(key, ref missing, parse) in rules {
        let value = match fields.remove(key) {
            Some(input) => parse(input)?,
            None => match missing {
                Required => return None,
                Optional => continue,
                Default(value) => value.clone(),
            },
        };
        out.insert(key.into(), value);
    }
    (!strict || fields.is_empty()).then_some(Value::Object(out))
}

fn config(raw: &RawValue) -> Option<Value> {
    object(
        raw,
        false,
        &[
            ("maxConcurrentWorkers", Default(json!(64)), nullable_integer),
            ("workerExecution", Optional, execution),
            ("containerRuntime", Optional, container),
            ("sentry", Optional, sentry),
            ("maxDelegationDepth", Default(json!(1)), |v| {
                integer(v, 1, 1)
            }),
            ("replayBytes", Default(json!(128 * 1024)), positive_integer),
            ("workerStallSeconds", Default(json!(60)), positive_integer),
            (
                "threadRetention",
                Default(retention(serde_json::from_str("{}").ok()?)?),
                retention,
            ),
            (
                "concurrency",
                Default(json!({"schemaVersion":1})),
                concurrency,
            ),
            ("budget", Default(json!({"schemaVersion":1})), budget),
        ],
    )
}

fn string(raw: &RawValue) -> Option<Value> {
    serde_json::from_str::<String>(raw.get())
        .ok()
        .map(Value::String)
}

fn text_if(raw: &RawValue, check: impl FnOnce(&str) -> bool) -> Option<Value> {
    let value = string(raw)?;
    check(value.as_str()?).then_some(value)
}

fn boolean(raw: &RawValue) -> Option<Value> {
    serde_json::from_str::<bool>(raw.get())
        .ok()
        .map(Value::Bool)
}

fn number(raw: &RawValue) -> Option<f64> {
    raw.get().parse::<f64>().ok().filter(|n| n.is_finite())
}

fn decimal(n: f64) -> Value {
    if n.fract() == 0.0 && (0.0..=MAX_SAFE as f64).contains(&n) {
        json!(n as u64)
    } else {
        json!(n)
    }
}

fn positive(raw: &RawValue) -> Option<Value> {
    number(raw).filter(|n| *n > 0.0).map(decimal)
}

const MAX_SAFE: u64 = 9_007_199_254_740_991;

fn integer(raw: &RawValue, min: u64, max: u64) -> Option<Value> {
    let n = number(raw)?;
    (n.fract() == 0.0 && (min as f64..=max as f64).contains(&n)).then(|| json!(n as u64))
}

fn positive_integer(raw: &RawValue) -> Option<Value> {
    integer(raw, 1, MAX_SAFE)
}

fn nullable_integer(raw: &RawValue) -> Option<Value> {
    if raw.get() == "null" {
        Some(Value::Null)
    } else {
        positive_integer(raw)
    }
}

fn retention(raw: &RawValue) -> Option<Value> {
    object(
        raw,
        false,
        &[
            ("maxAgeDays", Default(json!(7)), |v| {
                if v.get() == "null" {
                    Some(Value::Null)
                } else {
                    positive(v)
                }
            }),
            ("maxThreads", Default(json!(200)), nullable_integer),
            ("keepPinned", Default(json!(true)), boolean),
        ],
    )
}

fn execution(raw: &RawValue) -> Option<Value> {
    object(
        raw,
        true,
        &[
            ("defaultExecutor", Default(json!("host")), |v| {
                text_if(v, |s| matches!(s, "host" | "orbstack-container"))
            }),
            ("hostProfile", Default(json!("host-compatible")), string),
            ("containerProfile", Default(json!("ordinary")), string),
        ],
    )
}

fn sentry(raw: &RawValue) -> Option<Value> {
    let result = object(
        raw,
        true,
        &[
            ("enabled", Default(json!(false)), boolean),
            ("dsn", Optional, |v| {
                super::url::parse(string(v)?.as_str()?).map(Value::String)
            }),
            ("dailyEnvelopeCap", Optional, |v| integer(v, 0, 100000)),
            ("sampleRate", Default(json!(0.1)), |v| {
                number(v).filter(|n| (0.0..=1.0).contains(n)).map(decimal)
            }),
        ],
    )?;
    if result["enabled"] == true
        && (result.get("dsn").is_none() || result.get("dailyEnvelopeCap").is_none())
    {
        return None;
    }
    Some(result)
}

fn record(raw: &RawValue, parse: impl Fn(&str, &RawValue) -> Option<Value>) -> Option<Value> {
    let fields: Fields = serde_json::from_str(raw.get()).ok()?;
    let mut out = Map::new();
    for (key, raw) in fields {
        // Zod's record parser skips the prototype setter.
        if key != "__proto__" {
            let value = parse(&key, raw)?;
            out.insert(key, value);
        }
    }
    Some(Value::Object(out))
}

fn absolute(raw: &RawValue) -> Option<Value> {
    text_if(raw, |s| s.starts_with('/'))
}

fn authentication(provider: &str, raw: &RawValue) -> Option<Value> {
    let fields: Fields = serde_json::from_str(raw.get()).ok()?;
    match string(fields.get("kind")?)?.as_str()? {
        "api-key" => object(
            raw,
            true,
            &[("kind", Required, string), ("file", Required, absolute)],
        ),
        "codex-subscription" if provider == "codex" => object(
            raw,
            true,
            &[("kind", Required, string), ("authFile", Required, absolute)],
        ),
        "claude-subscription" if provider == "claude" => {
            if fields.contains_key("tokenFile") == fields.contains_key("keychainService") {
                return None;
            }
            object(
                raw,
                true,
                &[
                    ("kind", Required, string),
                    ("tokenFile", Optional, absolute),
                    ("keychainService", Optional, |v| {
                        text_if(v, |s| !s.is_empty())
                    }),
                ],
            )
        }
        _ => None,
    }
}

fn image(raw: &RawValue) -> Option<Value> {
    text_if(raw, |s| {
        s.strip_prefix("sha256:").is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        })
    })
}

fn container(raw: &RawValue) -> Option<Value> {
    let result = object(
        raw,
        true,
        &[
            ("endpoint", Required, |v| {
                text_if(v, |s| s.starts_with("unix:///"))
            }),
            ("image", Required, image),
            ("cpus", Default(json!(2)), positive),
            (
                "memoryBytes",
                Default(json!(4_u64 * 1024_u64.pow(3))),
                positive_integer,
            ),
            ("slots", Default(json!(2)), |v| integer(v, 1, 4)),
            ("network", Default(json!("egress")), |v| {
                text_if(v, |s| matches!(s, "egress" | "none"))
            }),
            ("attemptTimeoutMinutes", Default(json!(60)), |v| {
                integer(v, 1, 1440)
            }),
            ("codexWorkspaceIsolation", Default(json!("native")), |v| {
                text_if(v, |s| matches!(s, "native" | "container"))
            }),
            ("credentialFiles", Default(json!({})), |v| {
                record(v, |_, file| absolute(file))
            }),
            ("authentication", Default(json!({})), |v| {
                record(v, authentication)
            }),
        ],
    )?;
    for provider in result["authentication"].as_object()?.keys() {
        // TS checks credentialFiles[provider] === undefined, including inherited properties.
        if result["credentialFiles"].get(provider).is_some()
            || matches!(
                provider.as_str(),
                "constructor"
                    | "toString"
                    | "toLocaleString"
                    | "valueOf"
                    | "hasOwnProperty"
                    | "isPrototypeOf"
                    | "propertyIsEnumerable"
                    | "__defineGetter__"
                    | "__defineSetter__"
                    | "__lookupGetter__"
                    | "__lookupSetter__"
            )
        {
            return None;
        }
    }
    Some(result)
}

fn concurrency(raw: &RawValue) -> Option<Value> {
    object(
        raw,
        false,
        &[
            ("schemaVersion", Default(json!(1)), positive_integer),
            ("maxConcurrentJobs", Optional, positive_integer),
            ("maxConcurrentPerProvider", Optional, |v| {
                record(v, |key, n| {
                    if !key.starts_with(|c: char| c.is_ascii_lowercase())
                        || !key
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    {
                        return None;
                    }
                    positive_integer(n)
                })
            }),
            ("maxConcurrentPerRepository", Optional, positive_integer),
        ],
    )
}

fn budget(raw: &RawValue) -> Option<Value> {
    object(
        raw,
        false,
        &[
            ("schemaVersion", Default(json!(1)), positive_integer),
            ("maxJobs", Optional, positive_integer),
            ("maxWallClockMs", Optional, positive_integer),
            ("maxTotalTokens", Optional, positive_integer),
            ("maxArtifactBytes", Optional, positive_integer),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_load_broker_runtime_config_including_defaults_and_refinements() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("../../tests/fixtures/config-oracle.json")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(cases.len() > 100);
        for case in cases {
            if let Some(source) = case["source"].as_str() {
                fs::write(&path, source).unwrap();
            }
            if case["expected"].is_null() {
                let error = load(&path).expect_err(&case.to_string());
                assert_eq!(
                    error.to_string(),
                    format!("Invalid Cyberdeck broker config at {}", path.display())
                );
            } else {
                assert_eq!(
                    load(&path).unwrap_or_else(|e| panic!("{case}: {e}")),
                    case["expected"],
                    "{case}"
                );
            }
        }
    }
}
