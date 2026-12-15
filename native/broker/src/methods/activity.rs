//! Writable activity endpoint. Only lifecycle recovery has a writer to register.
use super::{RequestParams, invalid};
use crate::{
    jsjson,
    projection::{context::ReadContext, sessions::valid_uuid, shared::Cache},
    protocol::{MethodResult, RpcError},
    server::MethodRegistry,
    store::{AgentActivityStore, StoreError},
};
use serde_json::{Value, json, value::RawValue};
use std::sync::Arc;

mod params {
    use super::*;
    fn wrong(path: Option<&str>, expected: &str, value: Option<&Value>) -> Value {
        let received = match value {
            None => "undefined",
            Some(Value::Null) => "null",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Number(_)) => "number",
            Some(Value::Array(_)) => "array",
            Some(Value::Object(_)) => "object",
            Some(Value::String(_)) => "string",
        };
        json!({"expected":expected,"code":"invalid_type","path":path.as_slice(),
        "message":format!("Invalid input: expected {expected}, received {received}")})
    }
    pub(super) fn parse(raw: &(impl RequestParams + ?Sized)) -> Result<(String, bool), RpcError> {
        let p = raw.decode()?;
        let Some(obj) = p.as_object() else {
            return Err(invalid(&[wrong(None, "object", Some(&p))]));
        };
        let mut issues = Vec::new();
        let run = p["runId"].as_str();
        match run {
            None => issues.push(wrong(Some("runId"), "string", p.get("runId"))),
            Some(s) if !valid_uuid(s) => issues.push(
                json!({"origin":"string","code":"invalid_format","format":"uuid",
                "pattern":jsjson::UUID_PATTERN,"path":["runId"],"message":"Invalid UUID"}),
            ),
            _ => {}
        }
        let pinned = p["pinned"].as_bool();
        if pinned.is_none() {
            issues.push(wrong(Some("pinned"), "boolean", p.get("pinned")));
        }
        let extras: Vec<_> = obj
            .keys()
            .map(String::as_str)
            .filter(|k| !matches!(*k, "runId" | "pinned"))
            .collect();
        if !extras.is_empty() {
            let label = if extras.len() == 1 { "key" } else { "keys" };
            let keys = extras
                .iter()
                .map(|k| format!("\"{k}\""))
                .collect::<Vec<_>>()
                .join(", ");
            issues.push(json!({"code":"unrecognized_keys","keys":extras,"path":[],
                 "message":format!("Unrecognized {label}: {keys}")}));
        }
        match (run, pinned) {
            (Some(id), Some(pin)) if issues.is_empty() => Ok((id.to_owned(), pin)),
            _ => Err(invalid(&issues)),
        }
    }
}

fn error(e: StoreError) -> RpcError {
    let code = match &e {
        StoreError::Io(e) => e
            .raw_os_error()
            .map(|n| format!("{:?}", nix::errno::Errno::from_raw(n))),
        _ => None,
    };
    RpcError::new(
        code.unwrap_or_else(|| "INTERNAL_ERROR".into()),
        e.to_string(),
    )
}

pub fn pin(
    store: Option<&mut AgentActivityStore>,
    raw: &(impl RequestParams + ?Sized),
) -> MethodResult {
    let (run, pinned) = params::parse(raw)?;
    let store = store.ok_or_else(|| RpcError::new("INTERNAL_ERROR", "ACTIVITY_PIN_UNAVAILABLE"))?;
    store.pin(&run, pinned).map_err(error)?;
    Ok(json!({"runId":run,"pinned":pinned}))
}

pub(crate) fn register(
    registry: &mut MethodRegistry,
    ctx: Arc<ReadContext>,
    store: Option<AgentActivityStore>,
    lock: Arc<impl Send + Sync + 'static>,
) {
    let shared = registry.reads(ctx);
    let writer = Arc::new(parking_lot::Mutex::new(store));
    registry.register("activity.pin", move |_, params: Box<RawValue>| {
        let (writer, shared, guard) = (writer.clone(), shared.clone(), lock.clone());
        async move {
            tokio::task::spawn_blocking(move || {
                // Connection shutdown can cancel the waiter but not blocking I/O.
                let _guard = guard;
                let mut activity = writer.lock();
                let result = pin(activity.as_mut(), &params)?;
                shared.invalidate(Cache::Replay);
                Ok(result)
            })
            .await
            .map_err(|_| RpcError::new("INTERNAL_ERROR", "Request failed"))?
        }
    });
}
