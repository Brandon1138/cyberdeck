use super::*;
use crate::store::jobs::Adapter;

pub fn resolve_worker_execution(input: &Value, policy: &Value) -> Result<Value> {
    let orc = input["kind"] == "orchestrator";
    let executor = input["executor"].as_str().unwrap_or_else(|| {
        if orc {
            "host"
        } else {
            policy["defaultExecutor"].as_str().unwrap_or("host")
        }
    });
    let profile = match executor {
        CONTAINER if orc => return Err(err("ORCHESTRATOR_EXECUTOR_UNSUPPORTED")),
        "host" => policy["hostProfile"].as_str().unwrap_or("host-compatible"),
        CONTAINER => policy["containerProfile"].as_str().unwrap_or("ordinary"),
        _ => return Err(err("INVALID_REQUEST")),
    };
    if input.get("executionProfile").is_some_and(|p| p != profile) {
        return Err(err("EXECUTION_PROFILE_REFUSED"));
    }
    if !profile.starts_with(|c: char| c.is_ascii_lowercase())
        || profile.len() > 64
        || !profile
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        let pattern = "/^[a-z][a-z0-9-]{0,63}$/";
        let issue = json!({"origin":"string","code":"invalid_format","format":"regex","pattern":pattern,
            "path":["profile"],"message":format!("Invalid string: must match pattern {pattern}")});
        return Err(RegistryError::new(
            "INVALID_REQUEST",
            jsjson::pretty(&[issue]).map_err(|_| err("INVALID_JSON"))?,
        ));
    }
    Ok(json!({"executor":executor,"profile":profile}))
}

/// Install before dispatch. Cancel/report listeners retain the original adapter.
pub struct JobExecutionPolicy {
    pub adapter: Box<dyn Adapter>,
    pub policy: Value,
}
impl JobExecutionPolicy {
    fn validate(&self, input: &Value) -> std::result::Result<(), String> {
        let req = resolve_worker_execution(input.get("request").unwrap_or(input), &self.policy)
            .map_err(|e| e.message)?;
        if req["executor"] != "host" {
            return Err("JOB_EXECUTOR_UNSUPPORTED".into());
        }
        Ok(())
    }
}
impl Adapter for JobExecutionPolicy {
    fn begin(&self, input: &Value) -> crate::store::jobs::Handshake {
        match self.validate(input) {
            Ok(()) => self.adapter.begin(input),
            Err(message) => Box::pin(std::future::ready(Err(message))),
        }
    }
    fn dispatch(&self, input: &Value) -> std::result::Result<(), String> {
        self.validate(input)?;
        self.adapter.dispatch(input)
    }
    fn cancel(&self, input: &Value) -> crate::store::Result<Value> {
        self.adapter.cancel(input)
    }
}
