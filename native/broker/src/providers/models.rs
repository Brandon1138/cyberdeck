use super::{
    Environment, Terminal,
    commands::{CodexOrchestratorHome, CommandRequest, CommandRunner},
    environment::{Controls, build_provider_child_environment},
    trim,
};
use crate::jsjson;
use serde_json::{Value, json};
use std::collections::HashSet;

pub const CODEX_ORCHESTRATOR_CONFIG_ARGS: [&str; 4] = [
    "-c",
    "model_provider=\"openai\"",
    "-c",
    "plugins.\"headroom@headroom-marketplace\".enabled=false",
];

pub trait ProviderModelProbe {
    fn list(&self, provider: &str) -> Value;
}
pub struct CodexOrchestratorModelProbe<'a> {
    pub runner: &'a dyn CommandRunner,
    pub source: &'a Environment,
    pub home: Option<&'a dyn CodexOrchestratorHome>,
}
impl ProviderModelProbe for CodexOrchestratorModelProbe<'_> {
    fn list(&self, provider: &str) -> Value {
        if provider != "codex" {
            return json!({"unavailable":"Only Codex orchestrator discovery is configured"});
        }
        let failure = |reason: &str| json!({"unavailable":format!("First-party Codex model discovery failed: {reason}")});
        if let Some(home) = self.home
            && let Err(e) = home.prepare()
        {
            return failure(&e.to_string());
        }
        let env = build_provider_child_environment(
            self.source,
            "codex",
            "/",
            Terminal::Pipe,
            "orchestrator",
            None,
            Controls {
                codex_home: self.home.map(|home| home.directory()),
                ..Default::default()
            },
        );
        let mut args = vec!["debug", "models"];
        args.extend(CODEX_ORCHESTRATOR_CONFIG_ARGS);
        match self.runner.run(CommandRequest {
            executable: "codex",
            args: &args,
            cwd: "/",
            env: Some(&env),
            timeout_ms: 10000,
            max_buffer: 8 * 1024 * 1024,
        }) {
            Err(err) => failure(&err.message),
            Ok(output) => listing(
                parse_codex_model_catalog(&output),
                "First-party Codex model discovery",
            ),
        }
    }
}
pub struct CursorModelProbe<'a>(pub &'a dyn CommandRunner);
impl ProviderModelProbe for CursorModelProbe<'_> {
    fn list(&self, provider: &str) -> Value {
        if provider != "cursor" {
            return unavailable(provider);
        }
        match self.0.run(CommandRequest {
            executable: "agent",
            args: &["models"],
            cwd: "/",
            env: None,
            timeout_ms: 10000,
            max_buffer: 8 * 1024 * 1024,
        }) {
            Err(err) => json!({"unavailable":format!("agent models failed: {}",err.message)}),
            Ok(output) if is_grok_listing(&output) => {
                json!({"unavailable":"agent is Grok Build. Select grok with a current model ID. Cursor pins and Scout grants cannot be reused."})
            }
            Ok(output) => listing(parse_model_listing(&output), "agent models"),
        }
    }
}
pub struct GrokModelProbe<'a>(pub &'a dyn CommandRunner);
mod grok_catalog;
impl ProviderModelProbe for GrokModelProbe<'_> {
    fn list(&self, provider: &str) -> Value {
        if provider != "grok" {
            return unavailable(provider);
        }
        if let Some(models) = grok_catalog::initialize(self.0) {
            return listing(models, "Grok Build ACP");
        }
        match self.0.run(CommandRequest {
            executable: "grok",
            args: &["models"],
            cwd: "/",
            env: Some(&grok_catalog::environment()),
            timeout_ms: 5_000,
            max_buffer: 8 * 1024 * 1024,
        }) {
            Err(err) => json!({"unavailable":format!("grok models failed: {}",err.message)}),
            Ok(output) => listing(parse_grok_model_listing(&output), "grok models"),
        }
    }
}

fn is_grok_listing(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.trim() == "Available models:")
        && output.lines().any(|line| {
            line.starts_with("Default model:")
                || matches!(
                    line.trim(),
                    "- default" | "* default" | "* default (default)"
                )
        })
}

pub fn parse_grok_model_listing(output: &str) -> Vec<Value> {
    let mut seen = HashSet::new();
    output
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "Available models:")
        .skip(1)
        .filter(|line| !line.is_empty())
        .take_while(|line| matches!(line.as_bytes(), [b'-' | b'*', b' ' | b'\t', ..]))
        .filter_map(|line| {
            let item = line[1..].trim();
            let id = item.strip_suffix(" (default)").map_or(item, str::trim_end);
            (!matches!(id, "default" | "constructor" | "prototype") && valid(id) && seen.insert(id))
                .then(|| model(id, ""))
        })
        .collect()
}

pub struct AntigravityModelProbe<'a>(pub &'a dyn CommandRunner);
impl ProviderModelProbe for AntigravityModelProbe<'_> {
    fn list(&self, provider: &str) -> Value {
        if provider != "antigravity" {
            return unavailable(provider);
        }
        match self.0.run(CommandRequest {
            executable: "agy",
            args: &["models"],
            cwd: "/",
            env: None,
            timeout_ms: 10000,
            max_buffer: 8 * 1024 * 1024,
        }) {
            Err(err) => json!({"unavailable":format!("agy models failed: {}",err.message)}),
            Ok(output) => listing(parse_model_listing(&output), "agy models"),
        }
    }
}
pub struct OrchestratorModelProbe<'a> {
    pub codex: &'a dyn ProviderModelProbe,
    pub cursor: &'a dyn ProviderModelProbe,
    pub grok: &'a dyn ProviderModelProbe,
    pub antigravity: &'a dyn ProviderModelProbe,
}
impl ProviderModelProbe for OrchestratorModelProbe<'_> {
    fn list(&self, provider: &str) -> Value {
        match provider {
            "codex" => self.codex.list(provider),
            "cursor" => self.cursor.list(provider),
            "grok" => self.grok.list(provider),
            "antigravity" => self.antigravity.list(provider),
            _ => unavailable(provider),
        }
    }
}
fn unavailable(provider: &str) -> Value {
    json!({"unavailable":format!("{provider} has no orchestrator model discovery")})
}
fn listing(models: Vec<Value>, name: &str) -> Value {
    if models.is_empty() {
        json!({"unavailable":format!("{name} printed no recognizable model ids")})
    } else {
        json!({"models":models})
    }
}
pub(super) fn valid(id: &str) -> bool {
    id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}
fn model(id: &str, label: &str) -> Value {
    let mut value = json!({"id":id});
    if !trim(label).is_empty() {
        value["label"] = trim(label).into();
    }
    value
}
pub fn parse_model_listing(output: &str) -> Vec<Value> {
    let mut seen = HashSet::new();
    output
        .split('\n')
        .map(trim)
        .filter_map(|line| {
            let (id, label) = line
                .split_once('\t')
                .or_else(|| line.split_once(" - "))
                .unwrap_or((line, ""));
            let id = trim(id);
            (valid(id) && seen.insert(id)).then(|| model(id, label))
        })
        .collect()
}
pub fn parse_codex_model_catalog(output: &str) -> Vec<Value> {
    let Ok(data) = jsjson::document(output) else {
        return vec![];
    };
    let mut seen = HashSet::new();
    let mut models = vec![];
    for entry in data["models"].as_array().into_iter().flatten() {
        let slug = trim(entry["slug"].as_str().unwrap_or_default());
        if entry["visibility"] != "list" || !valid(slug) || !seen.insert(slug) {
            continue;
        }
        let mut value = model(slug, entry["display_name"].as_str().unwrap_or_default());
        let mut efforts = vec![];
        for level in entry["supported_reasoning_levels"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(
                effort @ ("low" | "medium" | "high" | "xhigh" | "max" | "ultra" | "persistent"),
            ) = level["effort"].as_str()
                && !efforts.contains(&effort)
            {
                efforts.push(effort);
            }
        }
        value["efforts"] = json!(efforts);
        models.push(value);
    }
    models
}
