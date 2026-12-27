use super::super::{
    CyberdeckMcpLaunch, Environment, Result,
    files::{read_optional_config, replace_unsynced},
    hooks::{HookCommand, NOTICE_HOOK_TIMEOUT_SECONDS, command_line, notice_hook_command_line},
    trim,
};
use crate::jsjson::{self, Document};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const FIRST_PARTY_BASE_URL: &str = "https://api.anthropic.com";
pub const TRANSCRIPT_HOOK_MATCHER: &str = "startup|resume|clear|compact";
pub const TRANSCRIPT_HOOK_TIMEOUT_SECONDS: u8 = 5;

pub fn user_settings_path(env: &Environment, home: &Path) -> PathBuf {
    env.get("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"))
        .join("settings.json")
}

/// The operator's own voice and screen choices. An orchestrator does not load
/// user settings, so these few are copied into its launch settings.
pub struct OperatorVoice(Document);
pub fn read_operator_voice(path: &Path) -> Option<OperatorVoice> {
    let mut source = read_optional_config(path)?;
    if source.get("voiceEnabled").is_some_and(|v| !v.is_boolean())
        || source.get("voice").is_some_and(|v| !v.is_object())
    {
        return None;
    }
    let mut voice = Document(json!({}));
    if let Some(enabled) = source.get("voiceEnabled") {
        voice["voiceEnabled"] = enabled.clone();
    }
    if let Some(prefs) = source.get_mut("voice") {
        if let Some(proto) = prefs.as_object_mut()?.shift_remove("__proto__") {
            jsjson::discard(proto);
        }
        voice["voice"] = prefs.take();
    }
    // Without it an orchestrator draws a different screen from every worker.
    if let Some(tui @ ("default" | "fullscreen")) = source["tui"].as_str() {
        voice["tui"] = tui.into();
    }
    if voice.as_object()?.is_empty() {
        None
    } else {
        Some(OperatorVoice(voice))
    }
}

/// Validate the entire list before admitting even one entry. Resolve only
/// operator-scope names and never allow replacement of the Cyberdeck server.
pub fn resolve_allowlisted_mcp_servers(allowlist: &Path, operator: &Path) -> Document {
    let mut servers = Document(json!({}));
    let Some(list) = read_optional_config(allowlist) else {
        return servers;
    };
    let Some(names) = list["servers"].as_array() else {
        return servers;
    };
    if names
        .iter()
        .any(|name| name.as_str().is_none_or(|s| trim(s).is_empty()))
    {
        return servers;
    }
    let mut names = names
        .iter()
        .filter_map(Value::as_str)
        .map(trim)
        .filter(|&s| s != "cyberdeck" && s != "__proto__")
        .peekable();
    if names.peek().is_none() {
        return servers;
    }
    if let Some(mut config) = read_optional_config(operator)
        && let Some(entries) = config.get_mut("mcpServers").and_then(Value::as_object_mut)
    {
        for name in names {
            if let Some(entry) = entries.swap_remove(name) {
                servers[name] = entry;
            }
        }
    }
    servers
}
pub fn mcp_config(
    mcp: &CyberdeckMcpLaunch,
    id: &str,
    list: &Path,
    operator: &Path,
) -> Result<String> {
    let mut servers = resolve_allowlisted_mcp_servers(list, operator);
    servers["cyberdeck"] = json!({"type":"stdio","command":mcp.node_path,"args":[mcp.cli_path,"mcp","--actor-session",id]});
    let mut config = Document(json!({}));
    config["mcpServers"] = servers.into_value();
    Ok(jsjson::stringify(&config)?)
}

pub fn transcript_hook_command_line(cmd: &HookCommand<'_>) -> String {
    command_line(&[
        &cmd.mcp.node_path,
        &cmd.mcp.cli_path,
        "transcript",
        "rebind",
        "--actor-session",
        cmd.session_id,
        "--state-directory",
        cmd.state_directory,
    ])
}
pub fn transcript_hooks(cmd: &HookCommand<'_>) -> Value {
    json!({"SessionStart":[{"matcher":TRANSCRIPT_HOOK_MATCHER,"hooks":[{"type":"command",
        "command":transcript_hook_command_line(cmd),"timeout":TRANSCRIPT_HOOK_TIMEOUT_SECONDS}]}]})
}
pub fn transcript_hook_settings(cmd: &HookCommand<'_>) -> Result<String> {
    Ok(jsjson::stringify(&json!({"hooks":transcript_hooks(cmd)}))?)
}
pub fn notice_hooks(cmd: &HookCommand<'_>) -> Value {
    let hooks = |event: &str| {
        json!([{"type":"command","command":notice_hook_command_line(cmd,"claude",event),
        "timeout":NOTICE_HOOK_TIMEOUT_SECONDS}])
    };
    json!({"PostToolUse":[{"matcher":".*","hooks":hooks("PostToolUse")}],
        "PostToolUseFailure":[{"matcher":".*","hooks":hooks("PostToolUseFailure")}],
        "Stop":[{"hooks":hooks("Stop")}]})
}
pub fn launch_settings(
    transcript: Option<&HookCommand<'_>>,
    notice: Option<&HookCommand<'_>>,
    orchestrator: bool,
    voice: Option<OperatorVoice>,
) -> Result<Option<String>> {
    if transcript.is_none() && !orchestrator {
        return Ok(None);
    }
    let mut settings = Document(json!({}));
    if let Some(cmd) = transcript {
        settings["hooks"] = transcript_hooks(cmd);
    }
    if orchestrator {
        if let Some(cmd) = notice
            && let Value::Object(hooks) = notice_hooks(cmd)
        {
            for (event, group) in hooks {
                settings["hooks"][event] = group;
            }
        }
        // Project/local settings can re-introduce a proxy even in a scrubbed
        // process. Command-line scope must win, including when cwd == HOME.
        settings["env"] = json!({"ANTHROPIC_BASE_URL":FIRST_PARTY_BASE_URL});
        if let Some(OperatorVoice(voice)) = voice
            && let Value::Object(fields) = voice.into_value()
        {
            for (key, value) in fields {
                settings[key] = value;
            }
        }
    }
    Ok(Some(jsjson::stringify(&settings)?))
}

fn encoded_id(id: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The installed command is still the TS CLI. This is its equivalent
/// hook boundary for an embedded runtime, with a caller-provided clock.
pub fn run_transcript_rebind(
    state: &Path,
    id: &str,
    payload: &str,
    observed_at: &str,
) -> Result<Value> {
    let unreadable = || json!({"recorded":false,"reason":"unreadable-payload"});
    let Ok(data) = jsjson::document(payload) else {
        return Ok(unreadable());
    };
    if ["session_id", "transcript_path", "cwd"]
        .iter()
        .any(|k| data[*k].as_str().is_none_or(str::is_empty))
        || data.get("source").is_some_and(|v| {
            !matches!(v.as_str(), Some("startup" | "resume" | "clear" | "compact"))
        })
    {
        return Ok(unreadable());
    }
    let binding = json!({"sessionId":id,"nativeSessionId":data["session_id"],"transcriptPath":data["transcript_path"],
        "cwd":data["cwd"],"source":data["source"].as_str().unwrap_or("startup"),"observedAt":observed_at});
    let path = state
        .join("threads/claude-conversations")
        .join(format!("{}.json", encoded_id(id)));
    replace_unsynced(&path, &format!("{}\n", jsjson::stringify(&binding)?), true)?;
    Ok(json!({"recorded":true,"binding":binding}))
}
