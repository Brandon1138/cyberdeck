//! Interactive and bounded Claude launches share safety, tool and env policy.
pub mod dispatch;
pub mod settings;
pub mod stream;
pub mod trust;
pub(crate) mod verify_auto;

use super::{
    CyberdeckMcpLaunch, Environment, Launch, LaunchFile, ProviderLaunchSpec, Result,
    SessionLaunchFiles, WorkspaceTrust,
    environment::{self, Controls},
    error, extend,
    hooks::HookCommand,
    permissions, required, unsupported_effort, worker,
};
use crate::jsjson;
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

const INSTRUCTIONS: &str = "provider-instructions.txt";
const SETTINGS: &str = "launch-settings.json";
const MCP: &str = "mcp-config.json";

fn safety(provider: &str, model: Option<&str>) -> Result<()> {
    if provider == "claude" && model.is_none() {
        const CODE: &str = "CLAUDE_LAUNCH_REQUIRES_EXPLICIT_MODEL";
        return Err(error(
            CODE,
            format!(
                "{CODE}: a live Claude launch requires an explicit operator-selected model; an omitted model is not treated as implicit authorization for the provider default"
            ),
        ));
    }
    Ok(())
}
fn no_subagents(args: &mut Vec<String>, orchestrator: bool) {
    // A second occurrence replaces the first. Always emit one combined list.
    extend(
        args,
        &[
            "--disallowedTools",
            if orchestrator {
                "Agent,Task,EnterPlanMode,Skill(update-config)"
            } else {
                "Agent,Task,EnterPlanMode"
            },
        ],
    );
}
fn ceilings(mut env: Environment) -> Environment {
    for (key, value) in [
        ("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS", "0"),
        ("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION", "0"),
        ("CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH", "0"),
        ("CLAUDE_CODE_DISABLE_EXPLORE_PLAN_AGENTS", "1"),
        ("CLAUDE_CODE_DISABLE_AGENT_VIEW", "1"),
    ] {
        env.insert(key.into(), value.into());
    }
    env
}

pub struct ClaudeProviderAdapter {
    pub source: Environment,
    pub home: PathBuf,
    /// Set only by the guest adapter. OrbStack inspects the bind mount before spawn.
    pub(crate) guest_workspace_mount: bool,
    /// App state root for worker-mcp.json and orchestrator-mcp.json.
    pub app_state: PathBuf,
    pub launch_files: SessionLaunchFiles,
    pub mcp: Option<CyberdeckMcpLaunch>,
    pub allowlist_path: Option<PathBuf>,
    pub operator_config_path: Option<PathBuf>,
    pub operator_settings_path: Option<PathBuf>,
    /// Enables transcript rebinds independently of whether MCP is injected.
    pub state_directory: Option<String>,
    pub native_session_id: Option<String>,
    pub workspace_trust: Option<Arc<WorkspaceTrust>>,
}

impl ClaudeProviderAdapter {
    pub fn new(source: Environment, home: PathBuf, app_state: PathBuf) -> Self {
        Self {
            source,
            home,
            guest_workspace_mount: false,
            app_state,
            launch_files: SessionLaunchFiles::default(),
            mcp: None,
            allowlist_path: None,
            operator_config_path: None,
            operator_settings_path: None,
            state_directory: None,
            native_session_id: None,
            workspace_trust: None,
        }
    }
    fn hook<'a>(&'a self, id: &'a str) -> Option<HookCommand<'a>> {
        Some(HookCommand {
            mcp: self.mcp.as_ref()?,
            session_id: id,
            state_directory: self.state_directory.as_deref()?,
        })
    }
}

impl ClaudeProviderAdapter {
    pub fn plan(&self, session: &mut Value, mode: Launch<'_>) -> Result<super::LaunchPlan> {
        let mut spec = self.build_spec(session, mode)?;
        session["approvalMode"] = "auto".into();
        let files = self.prepare_launch(session, &mut spec)?;
        Ok(super::LaunchPlan { spec, files })
    }
    fn id(&self) -> &'static str {
        "claude"
    }

    pub fn build_spec(&self, session: &mut Value, mode: Launch<'_>) -> Result<ProviderLaunchSpec> {
        safety(self.id(), session["model"].as_str())?;
        let id = required(session, "id")?;
        let cwd = required(session, "cwd")?;
        let orchestrator = session["kind"] == "orchestrator";
        let injected = session.get("kind").is_some() && self.mcp.is_some();
        let mut args = vec![];
        match mode {
            Launch::Start(_) => extend(&mut args, &["--session-id", id]),
            Launch::Resume => extend(
                &mut args,
                &["--resume", self.native_session_id.as_deref().unwrap_or(id)],
            ),
        }
        extend(
            &mut args,
            &["--name", session["name"].as_str().unwrap_or(id)],
        );
        let guest_mount = self.guest_workspace_mount
            && session["kind"] == "worker"
            && session["executor"] == "orbstack-container"
            && cwd == "/workspace";
        permissions::add(&mut args, self.id(), session, guest_mount)?;
        no_subagents(&mut args, orchestrator);
        extend(&mut args, &["--model", required(session, "model")?]);
        if let Some(effort) = session["effort"].as_str() {
            if effort == "ultra" || effort == "persistent" {
                return Err(unsupported_effort(self.id()));
            }
            extend(&mut args, &["--effort", effort]);
        }
        if session.get("providerInstructions").is_some() {
            extend(
                &mut args,
                &[
                    "--append-system-prompt-file",
                    &self.launch_files.path(id, INSTRUCTIONS)?.to_string_lossy(),
                ],
            );
        }
        if orchestrator {
            extend(
                &mut args,
                &["--remote-control", "--setting-sources", "project,local"],
            );
        }
        if injected {
            extend(
                &mut args,
                &[
                    "--mcp-config",
                    &self.launch_files.path(id, MCP)?.to_string_lossy(),
                    "--strict-mcp-config",
                ],
            );
        }
        if orchestrator || self.hook(id).is_some() {
            extend(
                &mut args,
                &[
                    "--settings",
                    &self.launch_files.path(id, SETTINGS)?.to_string_lossy(),
                ],
            );
        }
        if let Launch::Start(Some(prompt)) = mode {
            extend(&mut args, &["--", prompt]);
        }
        let env = environment::session_launch_environment(
            &self.source,
            self.id(),
            cwd,
            session,
            Controls {
                disable_updates: true,
                enable_tool_search: injected,
                ..Default::default()
            },
        );
        Ok(ProviderLaunchSpec {
            executable: self.id().into(),
            args,
            cwd: cwd.into(),
            env: ceilings(env),
            transport: None,
            sensitive_arg_indexes: vec![],
        })
    }

    pub(crate) fn prepare_launch(
        &self,
        session: &mut Value,
        _spec: &mut ProviderLaunchSpec,
    ) -> Result<Vec<LaunchFile>> {
        if let Some(trust) = &self.workspace_trust {
            trust(required(session, "cwd")?)?;
        }
        let id = required(session, "id")?;
        let mut files = vec![];
        if let Some(text) = session["providerInstructions"].as_str() {
            files.push(self.launch_files.plan(
                id,
                INSTRUCTIONS,
                jsjson::node_utf8(text).into_owned(),
            )?);
        }
        let orchestrator = session["kind"] == "orchestrator";
        let voice = if orchestrator {
            let path = self
                .operator_settings_path
                .clone()
                .unwrap_or_else(|| settings::user_settings_path(&self.source, &self.home));
            settings::read_operator_voice(&path)
        } else {
            None
        };
        let hook = self.hook(id);
        if let Some(body) =
            settings::launch_settings(hook.as_ref(), hook.as_ref(), orchestrator, voice)?
        {
            files.push(self.launch_files.plan(id, SETTINGS, body)?);
        }
        if let (Some(kind), Some(mcp)) = (session["kind"].as_str(), self.mcp.as_ref()) {
            let list = self
                .allowlist_path
                .clone()
                .unwrap_or_else(|| self.app_state.join(format!("{kind}-mcp.json")));
            let config = self
                .operator_config_path
                .clone()
                .unwrap_or_else(|| self.home.join(".claude.json"));
            files.push(self.launch_files.plan(
                id,
                MCP,
                settings::mcp_config(mcp, id, &list, &config)?,
            )?);
        }
        Ok(files)
    }
    pub fn cleanup_launch(&self, session: &Value) -> Result<()> {
        self.launch_files.remove(required(session, "id")?)
    }
}

#[derive(Serialize)]
pub struct HeadlessCommand {
    pub executable: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Environment,
    pub stdin: String,
}

pub struct HeadlessOptions {
    pub source: Environment,
    /// applyWorkerMode in the TS job adapter uses the broker's own environment.
    pub policy_source: Environment,
    pub home: PathBuf,
    pub include_partial_messages: bool,
}

pub fn build_headless_command(
    request: &Value,
    options: &HeadlessOptions,
) -> Result<HeadlessCommand> {
    let model = request["model"].as_str();
    safety(required(request, "provider")?, model)?;
    let cwd = required(request, "cwd")?;
    let mut args = vec![];
    extend(
        &mut args,
        &[
            "--print",
            "--input-format",
            "text",
            "--output-format",
            "stream-json",
            "--permission-mode",
            permissions::claude_mode(required(request, "sandbox")?, false)?,
        ],
    );
    no_subagents(&mut args, false);
    if options.include_partial_messages {
        args.push("--include-partial-messages".into());
    }
    if let Some(model) = model {
        extend(&mut args, &["--model", model]);
    }
    let env = environment::job_launch_environment(
        &options.source,
        "claude",
        cwd,
        request,
        Controls {
            disable_updates: true,
            ..Default::default()
        },
    );
    Ok(HeadlessCommand {
        executable: "claude".into(),
        args,
        cwd: cwd.into(),
        env: ceilings(env),
        stdin: worker::apply_worker_mode(
            required(request, "instruction")?,
            request["workerMode"].as_str(),
            &options.policy_source,
            &options.home,
        ),
    })
}
