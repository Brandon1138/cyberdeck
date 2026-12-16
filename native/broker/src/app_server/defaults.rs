use super::protocol::trim;
use crate::jsjson;
use indexmap::IndexMap;
use serde_json::Value;
use std::{io::Read, path::PathBuf};

pub type Environment = IndexMap<String, String>;
const COMPATIBILITY: &str = "PATH HOME USER LOGNAME SHELL TMPDIR LANG LC_ALL LC_CTYPE LC_COLLATE LC_MESSAGES LC_MONETARY LC_NUMERIC LC_TIME LC_PAPER LC_NAME LC_ADDRESS LC_TELEPHONE LC_MEASUREMENT LC_IDENTIFICATION TZ COLORTERM TERM TERM_PROGRAM TERM_PROGRAM_VERSION CLICOLOR CLICOLOR_FORCE FORCE_COLOR NO_COLOR XDG_CONFIG_HOME XDG_CACHE_HOME XDG_STATE_HOME SECURITYSESSIONID";
const LINUX: &str = "DISPLAY WAYLAND_DISPLAY XAUTHORITY XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS XDG_DATA_HOME WSL_INTEROP WSL_DISTRO_NAME";
const PROXY: &str = "HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY http_proxy https_proxy all_proxy no_proxy NODE_EXTRA_CA_CERTS SSL_CERT_FILE SSL_CERT_DIR REQUESTS_CA_BUNDLE CURL_CA_BUNDLE";

pub fn default_job_launch_environment(
    source: &Environment,
    provider: &str,
    request: &Value,
    linux: bool,
) -> Environment {
    let mut env = Environment::new();
    let provider_keys = match provider {
        "claude" => "CLAUDE_CONFIG_DIR ANTHROPIC_BASE_URL",
        "codex" => "CODEX_HOME OPENAI_BASE_URL",
        _ => "",
    };
    for group in [
        COMPATIBILITY,
        if linux { LINUX } else { "" },
        provider_keys,
        PROXY,
    ] {
        for key in group.split_ascii_whitespace() {
            if let Some(value) = source.get(key) {
                env.insert(key.into(), value.clone());
            }
        }
    }
    env.insert(
        "PWD".into(),
        request["cwd"].as_str().unwrap_or_default().into(),
    );
    env.insert("CYBERDECK_PROCESS_ROLE".into(), "worker".into());
    env.insert(
        "CYBERDECK_WORKER_MODE".into(),
        request["workerMode"].as_str().unwrap_or("normal").into(),
    );
    env
}
const MARKER: &str = "CAVEMAN MODE ACTIVE — Cyberdeck worker output policy.";
const FALLBACK: &str = "Respond terse like smart caveman. Keep all technical substance.
Drop articles, filler, pleasantries, and hedging. Fragments are fine.
Keep code, commands, API names, technical terms, and error strings exact.
Apply this policy to every response for this worker session.";

fn strip_frontmatter(text: &str) -> &str {
    let Some((head, body)) = text.split_once('\n') else {
        return text;
    };
    if !head.strip_prefix("---").is_some_and(|s| trim(s).is_empty()) {
        return text;
    }
    for (i, _) in body.match_indices("\n---") {
        if let Some((tail, content)) = body[i + 4..].split_once('\n')
            && trim(tail).is_empty()
        {
            return content;
        }
    }
    text
}
/// Called on a blocking worker, only when constructing a turn.
pub fn default_apply_worker_mode(
    instruction: &str,
    mode: Option<&str>,
    skill: Option<PathBuf>,
) -> String {
    if mode != Some("caveman") || instruction.contains(MARKER) {
        return instruction.into();
    }
    let path = skill
        .or_else(|| std::env::var_os("CYBERDECK_CAVEMAN_SKILL").map(PathBuf::from))
        .or_else(|| {
            std::env::home_dir().map(|p| p.join(".local/share/cyberdeck/caveman/SKILL.md"))
        });
    let mut buf = vec![];
    let skill = path
        .and_then(|path| std::fs::File::open(path).ok())
        .and_then(|file| file.take(1024 * 1024 + 1).read_to_end(&mut buf).ok())
        .filter(|&n| n <= 1024 * 1024)
        .map(|_| jsjson::from_utf16(String::from_utf8_lossy(&buf).encode_utf16()));
    let policy = skill
        .as_deref()
        .map(strip_frontmatter)
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(FALLBACK);
    format!("{MARKER}\n\n{policy}\n\nWORKER TASK\n{instruction}")
}

pub trait LaunchPolicy: Send + Sync {
    fn environment(&self, source: &Environment, request: &Value) -> Environment {
        default_job_launch_environment(source, "codex", request, cfg!(target_os = "linux"))
    }
    fn instruction(&self, text: &str, mode: Option<&str>) -> String {
        default_apply_worker_mode(text, mode, None)
    }
}
pub struct Defaults;
impl LaunchPolicy for Defaults {}
#[derive(Debug)]
pub struct AppServerCommand {
    pub executable: &'static str,
    pub args: Vec<&'static str>,
    pub cwd: String,
    pub env: Environment,
}
pub fn build_app_server_command(
    input: &Value,
    source: &Environment,
    policy: &dyn LaunchPolicy,
) -> AppServerCommand {
    let request = &input["request"];
    AppServerCommand {
        executable: "codex",
        args: vec![
            "app-server",
            "--stdio",
            "--strict-config",
            "--disable",
            "hooks",
        ],
        cwd: request["cwd"].as_str().unwrap_or_default().into(),
        env: policy.environment(source, request),
    }
}
