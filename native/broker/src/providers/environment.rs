//! Exact-name layers only. Never copy a source or a family prefix wholesale.
use super::Terminal;
use serde_json::Value;
pub type Environment = indexmap::IndexMap<String, String>;

const COMPATIBILITY: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_COLLATE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_PAPER",
    "LC_NAME",
    "LC_ADDRESS",
    "LC_TELEPHONE",
    "LC_MEASUREMENT",
    "LC_IDENTIFICATION",
    "TZ",
    "COLORTERM",
    "TERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "NO_COLOR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "SECURITYSESSIONID",
];
const LINUX: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_DATA_HOME",
    "WSL_INTEROP",
    "WSL_DISTRO_NAME",
];
const PROXY_TLS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
];

#[derive(Default, Clone, Copy)]
pub struct Controls<'a> {
    pub platform: Option<&'a str>,
    pub ssh_auth_sock: Option<&'a str>,
    /// Discovery overrides this one source value before copying the provider layer.
    pub codex_home: Option<&'a str>,
    pub disable_updates: bool,
    pub enable_tool_search: bool,
}

pub fn build_provider_child_environment(
    source: &Environment,
    provider: &str,
    cwd: &str,
    terminal: Terminal,
    role: &str,
    worker_mode: Option<&str>,
    controls: Controls<'_>,
) -> Environment {
    let mut env = Environment::new();
    let mut copy = |keys: &[&str]| {
        for &key in keys {
            if key == "CODEX_HOME"
                && let Some(home) = controls.codex_home
            {
                env.insert(key.into(), home.into());
            } else if let Some(value) = source.get(key) {
                env.insert(key.into(), value.clone());
            }
        }
    };
    copy(COMPATIBILITY);
    if controls.platform.unwrap_or(std::env::consts::OS) == "linux" {
        copy(LINUX);
    }
    match provider {
        "claude" => copy(&["CLAUDE_CONFIG_DIR", "ANTHROPIC_BASE_URL"]),
        "codex" => copy(&["CODEX_HOME", "OPENAI_BASE_URL"]),
        _ => {}
    }
    copy(PROXY_TLS);
    if role == "orchestrator" {
        env.shift_remove("ANTHROPIC_BASE_URL");
        env.shift_remove("OPENAI_BASE_URL");
    }
    env.insert("PWD".into(), cwd.into());
    if terminal == Terminal::Pty {
        env.insert("TERM".into(), "xterm-256color".into());
    }
    if let Some(sock) = controls.ssh_auth_sock {
        env.insert("SSH_AUTH_SOCK".into(), sock.into());
    }
    if controls.disable_updates {
        env.insert("DISABLE_UPDATES".into(), "1".into());
    }
    if controls.enable_tool_search {
        env.insert("ENABLE_TOOL_SEARCH".into(), "true".into());
    }
    env.insert("CYBERDECK_PROCESS_ROLE".into(), role.into());
    env.insert(
        "CYBERDECK_WORKER_MODE".into(),
        worker_mode.unwrap_or("normal").into(),
    );
    env
}

pub fn session_launch_environment(
    source: &Environment,
    provider: &str,
    cwd: &str,
    session: &Value,
    controls: Controls<'_>,
) -> Environment {
    build_provider_child_environment(
        source,
        provider,
        cwd,
        Terminal::Pty,
        session["kind"].as_str().unwrap_or("session"),
        session["workerMode"].as_str(),
        controls,
    )
}
pub fn job_launch_environment(
    source: &Environment,
    provider: &str,
    cwd: &str,
    request: &Value,
    controls: Controls<'_>,
) -> Environment {
    build_provider_child_environment(
        source,
        provider,
        cwd,
        Terminal::Pipe,
        "worker",
        request["workerMode"].as_str(),
        controls,
    )
}
