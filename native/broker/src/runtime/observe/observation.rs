//! Projection at the worker-turn port. Canonical commits and remote readiness
//! belong to the caller. A terminal redraw alone cannot settle a native turn.
use super::*;
use crate::{
    jsjson,
    store::{BoundSource, NativeTranscriptReader, ThreadTranscriptStore},
};
use serde_json::json;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeFailure<'a> {
    pub status: &'static str,
    pub reason: &'a str,
}

pub fn native_failure(e: &StoreError) -> NativeFailure<'_> {
    let code = e.code();
    let (status, reason) = match e {
        StoreError::Diagnostic {
            code: "ACTIVITY_SOURCE_ESCAPE" | "NATIVE_CONVERSATION_UNBOUND",
            ..
        } => ("conflict", code),
        StoreError::Invalid("NATIVE_SOURCE_MISSING") => ("missing", code),
        StoreError::Invalid(
            "NATIVE_EXECUTION_UNBOUND"
            | "NATIVE_CONVERSATION_UNBOUND"
            | "NATIVE_CONVERSATION_CLEARED",
        ) => ("unbound", code),
        StoreError::Invalid("NATIVE_BINDING_CONFLICT" | "ACTIVITY_SOURCE_ESCAPE") => {
            ("conflict", "NATIVE_BINDING_CONFLICT")
        }
        StoreError::Io(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            ("conflict", "NATIVE_BINDING_CONFLICT")
        }
        StoreError::Io(err) => (
            "source-error",
            match err.raw_os_error() {
                Some(libc::ENOENT) => "ENOENT",
                Some(libc::EACCES) => "EACCES",
                Some(libc::EPERM) => "EPERM",
                Some(libc::ENOTDIR) => "ENOTDIR",
                Some(libc::EIO) => "EIO",
                _ => "NATIVE_SOURCE_ERROR",
            },
        ),
        StoreError::Json(_) => ("source-error", "NATIVE_SOURCE_ERROR"),
        _ => ("source-error", code),
    };
    NativeFailure { status, reason }
}

/// A missing Claude file leaves its last binding status untouched. Only a
/// successful projection or an explicit binding refusal changes this history.
#[derive(Default)]
pub struct ClaudeBindingStatus(Option<&'static str>);

impl ClaudeBindingStatus {
    pub fn bound(&mut self) {
        self.0 = Some("bound");
    }

    pub fn get(&self) -> Option<&'static str> {
        self.0
    }

    pub fn failure<'a>(&mut self, e: &'a StoreError) -> NativeFailure<'a> {
        let (status, reason) = match e {
            StoreError::Invalid("NATIVE_BINDING_CWD_CONFLICT") => ("conflict", "foreign-cwd"),
            StoreError::Invalid("NATIVE_BINDING_MULTIPLE_CLAIMANTS") => {
                ("conflict", "attribution-conflict")
            }
            StoreError::Invalid("NATIVE_BINDING_INVALID") => ("source-error", "source-error"),
            StoreError::Invalid("NATIVE_CONVERSATION_CLEARED") => ("unbound", "cleared-unbound"),
            _ => return native_failure(e),
        };
        self.0 = Some(reason);
        NativeFailure { status, reason }
    }
}

fn fallback(input: &Value, now: &str) -> Value {
    json!({"providerTurnId":format!("fallback:{}",index(&input["turnNumber"])),"providerOccurredAt":now,
        "text":input["fallbackText"].as_str().unwrap_or("No useful provider output yet"),"transport":"terminal-replay-fallback"})
}

/// Host fallback. `claimed` includes the native ordinal and historical
/// semantic fallback ID, even after they have left the bounded ledger.
pub fn unavailable_host(
    input: &Value,
    ledger: &Value,
    claimed: bool,
    failure: NativeFailure<'_>,
    claude_status: Option<&str>,
    now: &str,
) -> Value {
    let provider = text(&input["provider"]);
    let native = matches!(provider, "claude" | "codex");
    let requested = if native {
        input["allowFallback"] == true
            && failure.status == "missing"
            && input["allowCodexBootstrap"] != true
    } else {
        input["allowFallback"]
            .as_bool()
            .unwrap_or(matches!(provider, "cursor" | "antigravity" | "grok"))
    };
    let n = index(&input["turnNumber"]);
    let allowed = requested && !claimed && n > index(&ledger["completedTurns"]);
    let mut out = json!({"sessionId":input["sessionId"],"provider":provider,"turnNumber":n});
    if native {
        merge(
            &mut out,
            &json!({"nativeSourceAvailable":false,"nativeSourceStatus":failure.status,
            "nativeFallbackAllowed":allowed,"nativeSourceReason":failure.reason,"nativeActivity":"unknown"}),
        );
    }
    let mut turns = Vec::new();
    if allowed
        && !list(&ledger["turns"])
            .iter()
            .any(|r| r["data"]["semanticTurnId"] == format!("{provider}:fallback:{n}"))
    {
        let mut turn = fallback(input, now);
        if native {
            let mut data = json!({});
            if provider == "claude"
                && let Some(status) = claude_status
            {
                data["claudeTranscriptStatus"] = status.into();
            }
            data["nativeSourceStatus"] = failure.status.into();
            data["nativeSourceReason"] = failure.reason.into();
            turn["data"] = data;
        }
        turns.push(turn);
    }
    out["turns"] = Value::Array(turns);
    out
}

/// Already-attributed, trusted host files only. Containers use descriptor
/// containment instead. Keep this object alive across polls for offset reuse.
pub struct BoundObservation {
    source: BoundSource,
    pub reader: NativeTranscriptReader,
}
impl BoundObservation {
    pub(crate) fn matches(&self, source: &BoundSource) -> bool {
        self.source.path == source.path
            && self.source.provider == source.provider
            && self.source.session_id == source.session_id
            && self.source.native_session_id == source.native_session_id
            && self.source.cwd == source.cwd
    }
    pub fn new(source: BoundSource) -> Self {
        Self {
            reader: NativeTranscriptReader::new(source.clone()),
            source,
        }
    }
    pub fn refresh(
        &mut self,
        store: &mut ThreadTranscriptStore,
        turn_number: u64,
        now: &str,
    ) -> Result<Value> {
        store.refresh_native(&mut self.reader, now)?;
        let mut batch = self.reader.observe_provider_turns()?;
        let source = &self.source;
        let head = if source.provider == "claude" {
            source.path.to_string_lossy()
        } else {
            std::borrow::Cow::Borrowed(source.native_session_id.as_str())
        };
        let version = format!(
            "{head}:{}:{}",
            self.reader.offset(),
            batch["evidence"]["id"].as_str().unwrap_or("unknown")
        );
        let mut out = json!({"sessionId":source.session_id,"provider":source.provider,"turnNumber":turn_number,
            "activityVersion":version,"nativeSourceAvailable":true,"nativeSourceStatus":"available","nativeFallbackAllowed":false,
            "nativeActivity":batch["activity"],"nativeSessionId":source.native_session_id});
        if let Some(e) = batch.get("evidence") {
            out["nativeActivityEvidence"] = e.clone();
        }
        out["turns"] = batch["turns"].take();
        Ok(out)
    }
}

pub struct PreparedObservation {
    pub observation: Value,
    pub running: Option<(Value, u64)>,
}

impl ContainerObservation {
    pub fn prepare(&self, ledger: &Value, number: u64) -> Result<PreparedObservation> {
        let s = &self.source;
        let receipts = list(&ledger["turns"]);
        let prefix = format!("{}:", s.provider);
        let seen = receipts
            .iter()
            .filter_map(|r| r["data"]["semanticTurnId"].as_str()?.strip_prefix(&prefix))
            .collect::<HashSet<_>>();
        let last = receipts
            .iter()
            .chain(ledger.get("lastNativeTurn"))
            .rev()
            .map(|r| &r["data"])
            .find(|d| {
                let path = &d["nativeActivity"]["path"];
                let legacy = d.get("nativeSessionId").is_none()
                    && d["nativeActivity"].get("path").is_none()
                    && d["nativeActivityId"].is_string();
                d["transport"] == "provider-native"
                    && d["provider"] == s.provider
                    && (d["nativeSessionId"] == s.native_session_id
                        || path.as_str() == s.path.to_str()
                        || legacy)
            });
        let after = if let Some(d) = last
            && let Some(key) = d["semanticTurnId"].as_str()
        {
            let id = jsjson::utf16_slice(key, jsjson::utf16_len(&prefix) as isize, None);
            self.boundaries
                .iter()
                .find(|b| {
                    b["providerTurnId"] == id
                        || d["nativeActivityId"].is_string()
                            && b["nativeActivityId"] == d["nativeActivityId"]
                })
                .map(|b| index(&b["throughOffset"]))
        } else {
            Some(0)
        };
        let turns = match after {
            Some(at) => self.selected_turns(at, &seen)?,
            None => vec![],
        };
        let running = if after.is_some() && turns.is_empty() {
            self.pending()
                .map(|v| (v, index(&ledger["completedTurns"]) + 1))
        } else {
            None
        };
        let mut out = json!({"sessionId":s.session_id,"provider":s.provider,"turnNumber":number,"turns":[],
            "nativeSourceAvailable":true,"nativeSourceStatus":"available","nativeFallbackAllowed":false,
            "nativeSessionId":s.native_session_id,"nativeActivity":self.activity,"activityVersion":self.activity_version()});
        out["turns"] = Value::Array(turns);
        if after.is_none() {
            out["nativeSourceReason"] = "NATIVE_COMPLETION_BOUNDARY_MISSING".into();
        }
        if let Some(e) = &self.evidence {
            out["nativeActivityEvidence"] = e.clone();
        }
        Ok(PreparedObservation {
            observation: out,
            running,
        })
    }
}

pub fn unavailable_container(
    session: &Value,
    input: &Value,
    ledger: Option<&Value>,
    failure: NativeFailure<'_>,
    now: &str,
) -> Value {
    let n = index(&input["turnNumber"]);
    let mut out = json!({"sessionId":session["id"],"provider":session["provider"],"turnNumber":n});
    let Some(ledger) = ledger else {
        merge(
            &mut out,
            &json!({"turns":[],"nativeSourceAvailable":false,"nativeSourceStatus":"source-error",
            "nativeSourceReason":"NATIVE_LEDGER_READ_ERROR","nativeActivity":"unknown","nativeFallbackAllowed":false}),
        );
        return out;
    };
    let allowed = failure.status == "missing"
        && input["allowFallback"] == true
        && n > index(&ledger["completedTurns"]);
    merge(
        &mut out,
        &json!({"nativeSourceAvailable":false,"nativeSourceStatus":failure.status,"nativeSourceReason":failure.reason,
        "nativeActivity":"unknown","nativeFallbackAllowed":allowed,"turns":[]}),
    );
    if allowed {
        let mut turn = fallback(input, now);
        turn["data"] = json!({"nativeCaptureStatus":"unavailable","nativeSourceStatus":failure.status,"nativeSourceReason":failure.reason});
        out["turns"] = Value::Array(vec![turn]);
    }
    out
}
