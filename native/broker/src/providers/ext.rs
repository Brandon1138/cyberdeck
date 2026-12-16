//! Runtime-wave provider ports. P2-MERGE(rt-prov-a): expose from providers/mod.rs,
//! share the LaunchSpec, child environment, worker mode and notice hook helpers.
#[path = "antigravity/mod.rs"]
pub mod antigravity;
#[path = "codex/mod.rs"]
pub mod codex;
#[path = "cursor/mod.rs"]
pub mod cursor;

use crate::{
    jsjson,
    store::{StoreError, files},
};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub type Environment = IndexMap<String, String>;
pub type Result<T> = std::result::Result<T, ProviderError>;

/// P2-MERGE(rt-spine): minimal broker-facing port until runtime/contract.rs
/// lands. Inputs are validated session records, never raw RPC parameters.
// RT-SEAM(rt-session): reconcile with runtime::contract::ProviderSessionAdapter.
#[allow(dead_code)]
pub trait ProviderSessionAdapter: Send + Sync {
    const ID: &'static str;
    fn build_launch_spec(&self, session: &Value, prompt: Option<&str>) -> Result<LaunchSpec>;
    fn build_resume_spec(&self, session: &Value) -> Result<LaunchSpec>;
    fn prepare_launch(
        &self,
        session: &Value,
        spec: &LaunchSpec,
    ) -> impl Future<Output = Result<()>> + Send;
    fn cleanup_launch(&self, _session: &Value) -> impl Future<Output = Result<()>> + Send {
        std::future::ready(Ok(()))
    }
    fn defer_initial_prompt(&self, _session: &Value) -> bool {
        false
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ProviderError {
    pub code: Option<&'static str>,
    pub message: String,
}
impl ProviderError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }
    fn coded(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            message: message.into(),
        }
    }
    fn resume(provider: &str) -> Self {
        Self::coded(
            "SESSION_RESUME_UNAVAILABLE",
            format!("{provider} conversation resume is not yet verified for Cyberdeck sessions"),
        )
    }

    fn io_at(error: io::Error, operation: &str, path: &Path) -> Self {
        let (code, detail) = match error.raw_os_error() {
            Some(libc::ENOENT) => ("ENOENT", "no such file or directory"),
            Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
            Some(libc::EISDIR) => ("EISDIR", "illegal operation on a directory"),
            Some(libc::EACCES) => ("EACCES", "permission denied"),
            Some(libc::EPERM) => ("EPERM", "operation not permitted"),
            Some(libc::EEXIST) => ("EEXIST", "file already exists"),
            Some(libc::ELOOP) => ("ELOOP", "too many symbolic links encountered"),
            Some(libc::EROFS) => ("EROFS", "read-only file system"),
            Some(libc::ECONNREFUSED) => ("ECONNREFUSED", "connection refused"),
            _ => return error.into(),
        };
        let message = if operation == "connect" {
            format!("connect {code} {}", path.display())
        } else if code == "EISDIR" && operation == "open" {
            format!("{code}: {detail}, read")
        } else {
            format!("{code}: {detail}, {operation} '{}'", path.display())
        };
        Self::coded(code, message)
    }
}
macro_rules! convert {
    ($($kind:ty),*) => { $(impl From<$kind> for ProviderError {
        fn from(error:$kind)->Self { Self::new(error.to_string()) }
    })* };
}
convert!(
    io::Error,
    StoreError,
    serde_json::Error,
    tokio::task::JoinError,
    tokio_tungstenite::tungstenite::Error
);

#[derive(Clone, Debug)]
pub struct CyberdeckMcpLaunch {
    pub node_path: String,
    pub cli_path: String,
}
impl CyberdeckMcpLaunch {
    fn server(&self, id: &str) -> Value {
        json!({"command":self.node_path,"args":[self.cli_path,"mcp","--actor-session",id]})
    }
}

#[derive(Clone, Debug)]
pub struct LaunchSpec {
    pub executable: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Environment,
    pub transport: Option<&'static str>,
    pub sensitive_arg_indexes: Vec<usize>,
    pub stdin: Option<String>,
}
impl LaunchSpec {
    pub fn to_value(&self) -> Value {
        let mut v =
            json!({"executable":self.executable,"args":self.args,"cwd":self.cwd,"env":self.env});
        if let Some(s) = self.transport {
            v["transport"] = s.into();
            v["sensitiveArgIndexes"] = json!(self.sensitive_arg_indexes);
        }
        if let Some(s) = &self.stdin {
            v["stdin"] = s.as_str().into();
        }
        v
    }
    fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.executable);
        cmd.env_clear()
            .envs(
                self.env
                    .iter()
                    .map(|(k, v)| (k, jsjson::node_utf8(v).into_owned())),
            )
            .current_dir(&self.cwd)
            .kill_on_drop(true);
        cmd
    }
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .ok_or_else(|| ProviderError::new(format!("Expected {key}")))
}

pub fn source_environment() -> Environment {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

// Only Cursor and Antigravity use this subset. Neither receives provider-specific keys.
fn environment(
    source: &Environment,
    cwd: &str,
    pty: bool,
    role: &str,
    mode: Option<&str>,
) -> Environment {
    const COMMON: &str = "PATH HOME USER LOGNAME SHELL TMPDIR LANG LC_ALL LC_CTYPE LC_COLLATE LC_MESSAGES LC_MONETARY LC_NUMERIC LC_TIME LC_PAPER LC_NAME LC_ADDRESS LC_TELEPHONE LC_MEASUREMENT LC_IDENTIFICATION TZ COLORTERM TERM TERM_PROGRAM TERM_PROGRAM_VERSION CLICOLOR CLICOLOR_FORCE FORCE_COLOR NO_COLOR XDG_CONFIG_HOME XDG_CACHE_HOME XDG_STATE_HOME SECURITYSESSIONID";
    const LINUX: &str = "DISPLAY WAYLAND_DISPLAY XAUTHORITY XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS XDG_DATA_HOME WSL_INTEROP WSL_DISTRO_NAME";
    const TLS: &str = "HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY http_proxy https_proxy all_proxy no_proxy NODE_EXTRA_CA_CERTS SSL_CERT_FILE SSL_CERT_DIR REQUESTS_CA_BUNDLE CURL_CA_BUNDLE";
    let mut env = Environment::new();
    for layer in [
        COMMON,
        if cfg!(target_os = "linux") { LINUX } else { "" },
        TLS,
    ] {
        for key in layer.split_ascii_whitespace() {
            if let Some(value) = source.get(key) {
                env.insert(key.into(), value.clone());
            }
        }
    }
    env.insert("PWD".into(), cwd.into());
    if pty {
        env.insert("TERM".into(), "xterm-256color".into());
    }
    env.insert("CYBERDECK_PROCESS_ROLE".into(), role.into());
    env.insert(
        "CYBERDECK_WORKER_MODE".into(),
        mode.unwrap_or("normal").into(),
    );
    env
}

fn session_env(source: &Environment, cwd: &str, s: &Value) -> Environment {
    environment(
        source,
        cwd,
        true,
        s["kind"].as_str().unwrap_or("session"),
        s["workerMode"].as_str(),
    )
}

// Called on the dispatch blocking worker. Worker policy is resolved by the broker,
// independently of the scrubbed environment the provider will receive.
fn instruction(request: &Value) -> Result<String> {
    const MARKER: &str = "CAVEMAN MODE ACTIVE — Cyberdeck worker output policy.";
    const FALLBACK: &str = "Respond terse like smart caveman. Keep all technical substance.\nDrop articles, filler, pleasantries, and hedging. Fragments are fine.\nKeep code, commands, API names, technical terms, and error strings exact.\nApply this policy to every response for this worker session.";
    let body = field(request, "instruction")?;
    if request["workerMode"] != "caveman" || body.contains(MARKER) {
        return Ok(body.into());
    }
    let path = std::env::var_os("CYBERDECK_CAVEMAN_SKILL")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| Path::new(&h).join(".local/share/cyberdeck/caveman/SKILL.md"))
        });
    let skill = path
        .and_then(|p| fs::read_to_string(p).ok())
        .unwrap_or_default();
    let mut policy = skill.as_str();
    if let Some((first, rest)) = skill.split_once('\n')
        && first.trim_end() == "---"
        && let Some((_, tail)) = rest.split_once("\n---")
        && let Some((space, text)) = tail.split_once('\n')
        && space.trim().is_empty()
    {
        policy = text;
    }
    let policy = if policy.trim().is_empty() {
        FALLBACK
    } else {
        policy.trim()
    };
    Ok(format!("{MARKER}\n\n{policy}\n\nWORKER TASK\n{body}"))
}

// JSON.stringify(..., null, 2) + LF. Only insert structural whitespace into
// jsjson output, preserving its key order, JS numbers and lone surrogates.
fn pretty(value: &Value) -> Result<String> {
    let compact = jsjson::stringify(value)?;
    let mut text = String::new();
    let mut quoted = false;
    let mut escape = false;
    let mut depth = 0;
    let mut prev = ' ';
    for c in compact.chars() {
        if quoted {
            text.push(c);
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                quoted = false;
            }
        } else {
            if matches!(c, ']' | '}') {
                depth -= 1;
            }
            let open = matches!(prev, '[' | '{');
            let close = matches!(c, ']' | '}');
            if open != close || prev == ',' {
                text.push('\n');
                for _ in 0..depth {
                    text.push_str("  ");
                }
            }
            text.push(c);
            match c {
                ':' => text.push(' '),
                '"' => quoted = true,
                '[' | '{' => depth += 1,
                _ => {}
            }
        }
        prev = c;
    }
    text.push('\n');
    Ok(text)
}

// Native provider settings use exclusive temporary files and rename without
// fsync or chmod of operator directories. Bootstrap receipts use store::files instead.
fn replace_settings(path: &Path, body: &str, pid: bool) -> Result<()> {
    let extra = if pid {
        format!("{}.", std::process::id())
    } else {
        String::new()
    };
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{extra}{}.tmp", uuid::Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        file.write_all(body.as_bytes())?;
        files::close(file)?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    files::optional(fs::remove_file(tmp))?;
    result
}

fn resolve(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    let mut resolved = PathBuf::new();
    for part in abs.components() {
        if part == std::path::Component::ParentDir {
            resolved.pop();
        } else {
            resolved.push(part);
        }
    }
    Ok(resolved)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}
#[cfg(test)]
mod fixture {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    pub struct Fixture {
        _dir: tempfile::TempDir,
        pub root: PathBuf,
        pub rows: Vec<Value>,
    }
    impl Fixture {
        pub fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let rows = include_str!("../../tests/oracles/rt-prov-b/golden.jsonl")
                .lines()
                .map(|line| {
                    jsjson::parse(&line.replace("@ROOT@", &root.to_string_lossy())).unwrap()
                })
                .collect();
            let f = Self {
                _dir: dir,
                root,
                rows,
            };
            fs::create_dir(f.cwd()).unwrap();
            f
        }
        pub fn get(&self, key: &str) -> &Value {
            self.rows.iter().find(|v| v["name"] == key).unwrap()
        }
        pub fn input(&self, key: &str) -> &str {
            self.get("inputs")[key].as_str().unwrap()
        }
        pub fn cwd(&self) -> &Path {
            Path::new(self.input("cwd"))
        }
        pub fn source(&self) -> Environment {
            self.get("inputs")["source"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().into()))
                .collect()
        }
        pub fn mcp(&self) -> CyberdeckMcpLaunch {
            let m = &self.get("inputs")["mcp"];
            CyberdeckMcpLaunch {
                node_path: m["nodePath"].as_str().unwrap().into(),
                cli_path: m["cliPath"].as_str().unwrap().into(),
            }
        }
        pub fn tree(&self, name: &str, root: &Path) {
            let expected = self.get(name)["files"].as_object().unwrap();
            let mut found = 0;
            let mut stack = vec![".".to_string()];
            while let Some(rel) = stack.pop() {
                found += 1;
                let path = root.join(&rel);
                let stat = fs::symlink_metadata(&path).unwrap();
                let entry = expected
                    .get(&rel)
                    .unwrap_or_else(|| panic!("{name}: unexpected {rel}"));
                if stat.is_symlink() {
                    assert_eq!(
                        fs::read_link(path).unwrap().to_string_lossy(),
                        entry["link"].as_str().unwrap()
                    );
                    continue;
                }
                assert_eq!(
                    stat.permissions().mode() & 0o777,
                    entry["mode"].as_u64().unwrap() as u32,
                    "{name} {rel}"
                );
                if stat.is_dir() {
                    for item in fs::read_dir(path).unwrap() {
                        let item = item.unwrap();
                        stack.push(
                            item.path()
                                .strip_prefix(root)
                                .unwrap()
                                .to_string_lossy()
                                .trim_start_matches("./")
                                .into(),
                        );
                    }
                } else {
                    assert_eq!(
                        fs::read_to_string(path).unwrap(),
                        entry["body"].as_str().unwrap(),
                        "{name} {rel}"
                    );
                }
            }
            assert_eq!(found, expected.len(), "{name} file count")
        }
    }
    pub fn seed(path: &Path, body: &str) {
        files::ensure_private_directory(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    pub fn error(e: ProviderError) -> Value {
        match e.code {
            Some(code) => json!({"code":code,"message":e.message}),
            None => json!({"message":e.message}),
        }
    }
    pub fn compare(actual: Result<LaunchSpec>, expected: &Value) {
        let value = actual.map(|s| s.to_value()).unwrap_or_else(error);
        assert_eq!(
            jsjson::stringify(&value).unwrap(),
            jsjson::stringify(expected).unwrap()
        );
    }
    pub fn clock() -> crate::store::jobs::Sources {
        crate::store::jobs::Sources::new(|| "2026-12-01T00:00:00.000Z".into(), String::new)
    }
}
