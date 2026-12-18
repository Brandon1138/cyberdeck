use super::super::{
    Environment, LaunchSpec, ProviderError, Result, environment, field, instruction,
};
use serde_json::Value;

fn unsafe_launch(reason: &str) -> ProviderError {
    ProviderError::coded(
        "ANTIGRAVITY_LAUNCH_UNSAFE",
        format!("ANTIGRAVITY_LAUNCH_UNSAFE: {reason}"),
    )
}
#[derive(Default)]
pub struct InteractiveOptions<'a> {
    pub prompt: Option<&'a str>,
    pub conversation_id: Option<&'a str>,
    pub host_directory: Option<&'a str>,
    pub settings_path: Option<&'a str>,
    pub isolated_server: bool,
    pub remote_control: bool,
}

fn build(
    r: &Value,
    source: &Environment,
    options: InteractiveOptions<'_>,
    headless: bool,
) -> Result<LaunchSpec> {
    let provider = field(r, "provider")?;
    if provider != "antigravity" {
        return Err(ProviderError::new(format!(
            "Antigravity adapter cannot run provider {provider}"
        )));
    }
    let model = r["model"].as_str();
    if let Some(id) = model {
        if id.split('-').any(|s| s.eq_ignore_ascii_case("fable")) {
            return Err(unsafe_launch(
                "Fable models are never launched through Antigravity",
            ));
        }
        if id.starts_with('-') {
            return Err(unsafe_launch(
                "an option-shaped model identifier is refused before argv construction",
            ));
        }
    }
    let mut args = Vec::new();
    if headless {
        args.extend(["--print".into(), instruction(r)?]);
    } else if let Some(conversation_id) = options.conversation_id {
        args.extend(["--conversation".into(), conversation_id.into()]);
    } else if let Some(text) = options.prompt {
        args.extend(["--prompt-interactive".into(), text.into()]);
    }
    if r["sandbox"] == "workspace-write" {
        return Err(ProviderError::coded(
            "ANTIGRAVITY_WORKSPACE_WRITE_UNSUPPORTED",
            "ANTIGRAVITY_WORKSPACE_WRITE_UNSUPPORTED: agy documents accept-edits, but committed evidence does not establish that it preserves workspace-write without automatic approval",
        ));
    }
    // Native Auto still allows agy to ask for approval. Keep one-shot jobs in Plan.
    let mode = if headless { "plan" } else { "auto" };
    args.extend(["--mode".into(), mode.into(), "--sandbox".into()]);
    if !headless {
        if options.isolated_server {
            args.push("--no-server".into());
        }
        if let Some(dir) = options.host_directory {
            args.extend(["--add-dir".into(), dir.into()]);
        }
        if let Some(settings) = options.settings_path {
            args.extend(["--settings".into(), settings.into()]);
        }
        if options.remote_control {
            args.push("--remote-control".into());
        }
    }
    if let Some(id) = model {
        args.extend(["--model".into(), id.into()]);
    }
    if !headless && let Some(e) = r["effort"].as_str() {
        if !matches!(e, "low" | "medium" | "high" | "xhigh" | "max") {
            return Err(unsafe_launch(&format!(
                "unsupported effort {e}; agy supports low, medium, high, xhigh, or max"
            )));
        }
        args.extend(["--effort".into(), e.into()]);
    }
    let cwd = field(r, "cwd")?;
    let env = if headless {
        environment(source, cwd, false, "worker", r["workerMode"].as_str())
    } else {
        environment(source, cwd, true, "session", None)
    };
    Ok(LaunchSpec {
        executable: "agy".into(),
        args,
        cwd: cwd.into(),
        env,
        stdin: Some(String::new()),
        transport: None,
        sensitive_arg_indexes: vec![],
    })
}
pub fn build_interactive_command(
    r: &Value,
    source: &Environment,
    prompt: Option<&str>,
) -> Result<LaunchSpec> {
    build(
        r,
        source,
        InteractiveOptions {
            prompt,
            ..Default::default()
        },
        false,
    )
}
pub fn build_interactive_command_with_options(
    r: &Value,
    source: &Environment,
    options: InteractiveOptions<'_>,
) -> Result<LaunchSpec> {
    build(r, source, options, false)
}
pub fn build_headless_command(r: &Value, source: &Environment) -> Result<LaunchSpec> {
    build(r, source, InteractiveOptions::default(), true)
}
