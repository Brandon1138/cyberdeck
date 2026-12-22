//! Top-level Codex selection and preflight. The platform-specific remote
//! bridge, isolated home and native config reader live in rt-prov-b.
use super::{
    CyberdeckMcpLaunch, Environment, Launch, LaunchFile, ProviderLaunchSpec, Result,
    WorkspaceTrust,
    commands::{CodexOrchestratorHome, CommandFailure, CommandRequest, CommandRunner},
    environment::{Controls, session_launch_environment},
    error, extend,
    images::provider_image_launch_args,
    models::CODEX_ORCHESTRATOR_CONFIG_ARGS,
    permissions, required, resume, trim, whitespace,
    worker::caveman_worker_policy,
};
use crate::jsjson;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};

pub type DeveloperInstructionsReader =
    dyn Fn(&str, &Environment) -> Result<Option<String>> + Send + Sync;
pub struct RemoteLauncher {
    /// Absolute dist/src/providers/codex/remote-mcp-launch.js or TS equivalent.
    pub path: String,
    pub node_path: String,
    /// Resolution of tsx in the source tree only.
    pub tsx: Option<String>,
}
pub struct CodexProviderAdapter {
    pub source: Environment,
    pub home: PathBuf,
    pub sessions_directory: Option<PathBuf>,
    pub conversations_directory: Option<PathBuf>,
    pub native_session_id: Option<String>,
    pub mcp: Option<CyberdeckMcpLaunch>,
    pub runner: Arc<dyn CommandRunner>,
    pub remote: RemoteLauncher,
    pub orchestrator_home: Option<Arc<dyn CodexOrchestratorHome>>,
    pub workspace_trust: Option<Arc<WorkspaceTrust>>,
    pub read_instructions: Arc<DeveloperInstructionsReader>,
}
impl CodexProviderAdapter {
    pub fn plan(&self, session: &mut Value, mode: Launch<'_>) -> Result<super::LaunchPlan> {
        let mut spec = self.build_spec(session, mode)?;
        let files = self.prepare_launch(session, &mut spec)?;
        Ok(super::LaunchPlan { spec, files })
    }
    fn id(&self) -> &'static str {
        "codex"
    }
    pub fn submit_input(&self, message: &str) -> Vec<u8> {
        super::codex::native_session_identity::submit_input(message)
    }
    pub fn build_spec(&self, session: &mut Value, mode: Launch<'_>) -> Result<ProviderLaunchSpec> {
        let mut args = vec![];
        let native = match mode {
            Launch::Start(_) => None,
            Launch::Resume => {
                args.push("resume".into());
                Some(match &self.native_session_id {
                    Some(id) => id.clone(),
                    None => resume::find(self, session)?,
                })
            }
        };
        let orchestrator = session["kind"] == "orchestrator";
        let cwd = required(session, "cwd")?.to_owned();
        extend(
            &mut args,
            &["--no-alt-screen", "-C", &cwd, "--disable", "hooks"],
        );
        if orchestrator {
            extend(&mut args, &["--remote", "unix://"]);
            extend(&mut args, &CODEX_ORCHESTRATOR_CONFIG_ARGS);
        } else {
            args.push("--no-daemon".into());
        }
        permissions::add(&mut args, self.id(), session, false)?;
        if let Some(model) = session["model"].as_str() {
            extend(&mut args, &["-m", model]);
        }
        if let Some(effort) = session.get("effort") {
            extend(
                &mut args,
                &[
                    "-c",
                    &format!("model_reasoning_effort={}", jsjson::stringify(effort)?),
                ],
            );
        }
        if let Some(text) = session["providerInstructions"].as_str() {
            extend(&mut args, &["-c", &self.instructions(session, Some(text))?]);
            session["codexActorMarker"] = true.into();
        }
        if session.get("kind").is_some()
            && let Some(mcp) = &self.mcp
        {
            let cmd = jsjson::stringify(&json!(mcp.node_path))?;
            let params = jsjson::stringify(&json!([
                mcp.cli_path,
                "mcp",
                "--actor-session",
                session["id"]
            ]))?;
            extend(
                &mut args,
                &[
                    "-c",
                    &format!("mcp_servers.cyberdeck.command={cmd}"),
                    "-c",
                    &format!("mcp_servers.cyberdeck.args={params}"),
                ],
            );
        }
        if let Some(native) = native {
            args.push(native);
        } else {
            args.extend(provider_image_launch_args(
                self.id(),
                session["imageAttachments"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            ));
            if let Launch::Start(Some(prompt)) = mode {
                extend(&mut args, &["--", prompt]);
            }
        }
        let mut env =
            session_launch_environment(&self.source, self.id(), &cwd, session, Controls::default());
        if orchestrator && let Some(home) = &self.orchestrator_home {
            env.insert("CODEX_HOME".into(), home.directory().into());
        }
        Ok(ProviderLaunchSpec {
            executable: self.id().into(),
            args,
            cwd,
            env,
            transport: None,
            sensitive_arg_indexes: vec![],
        })
    }
    pub(crate) fn prepare_launch(
        &self,
        session: &mut Value,
        spec: &mut ProviderLaunchSpec,
    ) -> Result<Vec<LaunchFile>> {
        if let Some(trust) = &self.workspace_trust {
            trust(required(session, "cwd")?)?;
        }
        let orchestrator = session["kind"] == "orchestrator";
        if orchestrator {
            self.connect(spec).map_err(|cause| {
                let detail = command_failure(cause);
                let id = session["id"].as_str().unwrap_or_default();
                error(
                    "CODEX_REMOTE_CONTROL_UNAVAILABLE",
                    format!("Could not start Codex Remote Control{detail} (orchestrator {id})"),
                )
            })?;
        }
        if spec.args.contains(&self.remote.path) {
            return Ok(vec![]);
        }
        if session.get("providerInstructions").is_none()
            && session["executor"] != "orbstack-container"
        {
            let inherited = (self.read_instructions)(&spec.cwd, &spec.env)?;
            let config = self.instructions(session, inherited.as_deref())?;
            let positional = spec.args.iter().position(|v| v == "--");
            let boundary = positional.unwrap_or(spec.args.len());
            if let Some(index) = spec.args[..boundary].windows(2).position(|w| {
                matches!(w[0].as_str(), "-c" | "--config")
                    && w[1].starts_with("developer_instructions=")
            }) {
                spec.args[index + 1] = config;
            } else {
                let at = positional.unwrap_or_else(|| {
                    spec.args.len()
                        - usize::from(spec.args.first().is_some_and(|arg| arg == "resume"))
                });
                spec.args.splice(at..at, ["-c".into(), config]);
            }
            session["codexActorMarker"] = true.into();
        }
        if orchestrator {
            let mut prefix = vec![];
            if self.remote.path.ends_with(".ts") {
                let loader =
                    self.remote.tsx.as_deref().ok_or_else(|| {
                        error("CODEX_CONFIG_UNAVAILABLE", "TS launcher requires tsx")
                    })?;
                extend(&mut prefix, &["--import", loader]);
            }
            extend(
                &mut prefix,
                &[
                    &self.remote.path,
                    "--actor-session",
                    required(session, "id")?,
                ],
            );
            if let Some(mcp) = &self.mcp {
                extend(
                    &mut prefix,
                    &["--mcp-node", &mcp.node_path, "--mcp-cli", &mcp.cli_path],
                );
            }
            prefix.push("--".into());
            spec.args.splice(0..0, prefix);
            spec.executable = self
                .mcp
                .as_ref()
                .map(|m| &m.node_path)
                .unwrap_or(&self.remote.node_path)
                .clone();
        }
        Ok(vec![])
    }
}

impl CodexProviderAdapter {
    fn instructions(&self, session: &Value, inherited: Option<&str>) -> Result<String> {
        let id = required(session, "id")?;
        let mut text = inherited.map(str::to_owned);
        if session["kind"] != "orchestrator"
            && session["workerMode"] == "caveman"
            && session["executor"] != "orbstack-container"
        {
            let policy = caveman_worker_policy(&self.source, &self.home);
            text = Some(match inherited.filter(|s| !s.is_empty()) {
                Some(original) => format!("{original}\n\n{policy}"),
                None => policy,
            });
        }
        let text = super::codex::native_session_identity::codex_developer_instructions(
            id,
            text.as_deref(),
        );
        Ok(format!(
            "developer_instructions={}",
            jsjson::stringify(&Value::String(text))?
        ))
    }

    fn connect(&self, spec: &ProviderLaunchSpec) -> std::result::Result<(), CommandFailure> {
        if let Some(home) = &self.orchestrator_home {
            home.prepare().map_err(|err| err.to_string())?;
        }
        let stdout = self.runner.run(CommandRequest {
            executable: "codex",
            args: &["remote-control", "start", "--json"],
            cwd: &spec.cwd,
            env: Some(&spec.env),
            timeout_ms: 30000,
            max_buffer: 1024 * 1024,
        })?;
        let response =
            jsjson::document(&stdout).map_err(|err| jsjson::syntax_message(&stdout, &err))?;
        let status = &response["status"];
        if status == "connected" {
            return Ok(());
        }
        let status = match status {
            Value::Null => "unknown".into(),
            Value::String(s) => s.clone(),
            Value::Object(_) => "[object Object]".into(),
            _ => jsjson::stringify(status).unwrap_or_default(),
        };
        Err(format!("connection is {status}; check the Codex daemon's RC status and whether another app already owns this installation's remote connection").into())
    }
}
fn command_failure(cause: CommandFailure) -> String {
    let Some(value) = [cause.stderr, cause.stdout, cause.message]
        .into_iter()
        .find(|s| !trim(s).is_empty())
    else {
        return String::new();
    };
    let detail = value
        .split(whitespace)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    format!(": {}", jsjson::utf16_slice(&detail, 0, Some(2000)))
}

#[tokio::test]
async fn remote_timeout_preserves_partial_streams_and_clips_detail() {
    use super::commands::{CommandRequest, CommandRunner, HostCommandRunner};
    let handle = tokio::runtime::Handle::current();
    let failure = tokio::task::spawn_blocking(move || {
        HostCommandRunner(handle).run(CommandRequest {
            executable: "/bin/sh",
            args: &["-c", "printf 'fallback'; printf '  provider\\n  diagnostic  %02050d' 0 >&2; exec /bin/sleep 5"],
            cwd: "/",
            env: Some(&Default::default()),
            timeout_ms: 250,
            max_buffer: 4096,
        }).unwrap_err()
    }).await.unwrap();
    assert_eq!(failure.stdout, "fallback");
    assert!(failure.stderr.starts_with("  provider\n  diagnostic"));
    let detail = command_failure(failure.clone());
    assert!(detail.starts_with(": provider diagnostic 0"));
    assert_eq!(detail.len(), 2002);
    assert_eq!(
        command_failure(CommandFailure {
            stderr: String::new(),
            ..failure
        }),
        ": fallback"
    );
}
