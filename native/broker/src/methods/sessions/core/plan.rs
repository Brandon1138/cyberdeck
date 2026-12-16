use super::*;
use crate::{
    providers::{images, worker},
    runtime::registry::Adapter,
};
pub(super) fn selection(request: &mut Value, policy: &Value) -> Result<()> {
    let orchestrator = request["kind"] == "orchestrator";
    if orchestrator && request["executor"] == "orbstack-container" {
        return Err(Error::new(
            "ORCHESTRATOR_EXECUTOR_UNSUPPORTED",
            "ORCHESTRATOR_EXECUTOR_UNSUPPORTED",
        ));
    }
    let executor = request["executor"].as_str().unwrap_or_else(|| {
        if orchestrator {
            "host"
        } else {
            policy["defaultExecutor"].as_str().unwrap_or("host")
        }
    });
    let profile = if executor == "host" {
        policy["hostProfile"].as_str().unwrap_or("host-compatible")
    } else {
        policy["containerProfile"].as_str().unwrap_or("ordinary")
    };
    if request
        .get("executionProfile")
        .is_some_and(|p| p != profile)
    {
        return Err(Error::new(
            "EXECUTION_PROFILE_REFUSED",
            "EXECUTION_PROFILE_REFUSED",
        ));
    }
    request["executor"] = executor.into();
    request["executionProfile"] = profile.into();
    let provider = text(&request["provider"]);
    let n = request["imageAttachments"].as_array().map_or(0, Vec::len);
    if n > 0 && !images::provider_attaches_images_at_launch(provider) {
        return Err(Error::new(
            "PROVIDER_NO_IMAGE_INPUT",
            images::image_input_refusal(provider, n),
        ));
    }
    Ok(())
}

pub(super) fn resolved(plan: &LaunchPlan, resume: bool) -> Value {
    let mode = if resume {
        providers::Launch::Resume
    } else {
        providers::Launch::Start(None)
    };
    providers::resolved_launch_record(&providers::runtime::spec(&plan.launch), mode, &now())
}

impl SessionCore {
    pub(super) async fn plan(
        &self,
        adapter: &Adapter,
        draft: &mut Value,
        prompt: Option<&str>,
        deferred: bool,
        resume: bool,
    ) -> Result<(LaunchPlan, Option<String>)> {
        if draft["executor"] == "orbstack-container" && self.execution.get().is_none() {
            return Err(Error::new("EXECUTOR_UNAVAILABLE", "EXECUTOR_UNAVAILABLE"));
        }
        let mut copy = draft.clone();
        let adapter = adapter.clone();
        let prompt = prompt.map(str::to_owned);
        let home = self.home.clone();
        let (updated, plan, prompt) = blocking(move || {
            let prompt = prompt.map(|raw| {
                if copy["profile"] == "scout" {
                    return raw;
                }
                let worker = copy["kind"] != "orchestrator";
                let container = copy["executor"] == "orbstack-container";
                let message = if worker && copy["provider"] == "codex" && !container {
                    raw
                } else {
                    worker::apply_worker_mode(
                        &raw,
                        copy["workerMode"].as_str(),
                        &providers::source_environment(),
                        &home,
                    )
                };
                if worker {
                    worker::add_worker_reporting_guidance(&message, text(&copy["id"]), container)
                } else {
                    message
                }
            });
            let plan = adapter.build_draft(
                &mut copy,
                if deferred { None } else { prompt.as_deref() },
                resume,
            )?;
            Ok((copy, plan, prompt))
        })
        .await?;
        *draft = updated;
        Ok((plan, prompt))
    }
}
