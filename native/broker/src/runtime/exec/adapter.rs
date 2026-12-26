//! Build guest specs from an empty environment. The provider adapter reads
//! resume evidence and local MCP files, so run build_* on the blocking pool.
use super::*;
use crate::providers::{
    self, CyberdeckMcpLaunch, Launch, SessionLaunchFiles,
    claude::ClaudeProviderAdapter,
    codex_adapter::{CodexProviderAdapter, RemoteLauncher},
};
use bytes::Bytes;

pub(super) fn allowed(key: &str) -> bool {
    matches!(
        key,
        "TERM"
            | "DISABLE_UPDATES"
            | "ENABLE_TOOL_SEARCH"
            | "CYBERDECK_PROCESS_ROLE"
            | "CYBERDECK_WORKER_MODE"
            | "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"
            | "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS"
    )
}
// The guest build needs the concrete native builders (spec, then clean, then
// files), not the runtime contract's whole-plan entry point.
enum Native {
    Claude(ClaudeProviderAdapter),
    Codex(CodexProviderAdapter),
}
impl Native {
    fn build_spec(
        &self,
        guest: &mut Value,
        mode: Launch<'_>,
    ) -> crate::store::Result<providers::ProviderLaunchSpec> {
        match self {
            Self::Claude(a) => a.build_spec(guest, mode),
            Self::Codex(a) => a.build_spec(guest, mode),
        }
    }
    fn prepare_launch(
        &self,
        guest: &mut Value,
        spec: &mut providers::ProviderLaunchSpec,
    ) -> crate::store::Result<Vec<providers::LaunchFile>> {
        match self {
            Self::Claude(a) => a.prepare_launch(guest, spec),
            Self::Codex(a) => a.prepare_launch(guest, spec),
        }
    }
}
pub struct ContainerProviderAdapter {
    pub host: Arc<dyn ProviderSessionAdapter>,
    pub root: PathBuf,
    pub container_isolation: bool,
    pub runner: Arc<dyn CommandRunner>,
}
impl ContainerProviderAdapter {
    fn native_id(&self, id: &str) -> Result<String> {
        let v = read(&self.root.join(format!("native-bindings/{id}.json")))?;
        if v["sessionId"] != id
            || v["provider"] != self.id()
            || !valid_uuid(text(&v["nativeSessionId"]))
            || text(&v["relativePath"]).is_empty()
            || v.get("executionId").is_some_and(|s| !valid_uuid(text(s)))
            || v.as_object().is_none_or(|o| {
                o.keys().any(|k| {
                    !matches!(
                        k.as_str(),
                        "sessionId"
                            | "provider"
                            | "nativeSessionId"
                            | "relativePath"
                            | "executionId"
                    )
                })
            })
        {
            return Err(err("NATIVE_BINDING_CONFLICT"));
        }
        Ok(text(&v["nativeSessionId"]).into())
    }
    fn guest_plan(&self, record: &Value, mode: Launch<'_>) -> Result<LaunchPlan> {
        let id = uuid(text(&record["id"]))?;
        let native = if matches!(mode, Launch::Resume) {
            Some(self.native_id(id)?)
        } else {
            None
        };
        let ws = &record["workspace"];
        if ws["provisioning"] == "worker-provisioned"
            || ws["writableRoots"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            return Err(err("CONTAINER_WORKSPACE_POLICY_UNSUPPORTED"));
        }
        if record["profile"] == "scout"
            || record["imageAttachments"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            return Err(err("CONTAINER_PROVIDER_MODE_UNSUPPORTED"));
        }
        if record["kind"] == "orchestrator" {
            return Err(err("ORCHESTRATOR_EXECUTOR_UNSUPPORTED"));
        }
        let mut guest = record.clone();
        guest["cwd"] = "/workspace".into();
        guest
            .as_object_mut()
            .ok_or_else(|| err("INVALID_REQUEST"))?
            .shift_remove("workspace");
        let mcp = Some(CyberdeckMcpLaunch {
            node_path: "node".into(),
            cli_path: "/opt/cyberdeck/mcp.mjs".into(),
        });
        let adapter = match self.id() {
            "claude" => {
                let mut a = ClaudeProviderAdapter::new(
                    Default::default(),
                    "/home/worker".into(),
                    self.root.clone(),
                );
                a.guest_workspace_mount = true;
                a.mcp = mcp;
                a.native_session_id = native;
                a.launch_files = SessionLaunchFiles("/run/credentials/launch".into());
                a.allowlist_path = Some(self.root.join("no-ambient-mcp.json"));
                a.operator_config_path = Some(self.root.join("no-ambient-provider-config.json"));
                Native::Claude(a)
            }
            "codex" => Native::Codex(CodexProviderAdapter {
                source: Default::default(),
                home: "/home/worker".into(),
                sessions_directory: Some(
                    self.root
                        .join("provider-state")
                        .join(id)
                        .join(".codex/sessions"),
                ),
                conversations_directory: None,
                native_session_id: native,
                mcp,
                runner: self.runner.clone(),
                remote: RemoteLauncher {
                    path: "/opt/cyberdeck/remote-mcp-launch.js".into(),
                    node_path: "node".into(),
                    tsx: None,
                },
                orchestrator_home: None,
                workspace_trust: None,
                read_instructions: Arc::new(|_, _| Ok(None)),
            }),
            _ => return Err(err("CONTAINER_PROVIDER_UNSUPPORTED")),
        };
        let mut spec = adapter.build_spec(&mut guest, mode).map_err(store_err)?;
        self.clean(&mut spec)?;
        let host_path = self.root.join("credentials").join(id).join("launch");
        let files = adapter
            .prepare_launch(&mut guest, &mut spec)
            .map_err(store_err)?
            .into_iter()
            .map(|file| {
                let relative = file
                    .path
                    .strip_prefix("/run/credentials/launch")
                    .map_err(|_| err("CONTAINER_PATH_MAP_INVALID"))?;
                Ok(LaunchFile {
                    path: host_path.join(relative),
                    body: Bytes::from(file.contents),
                    mode: file.mode,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(LaunchPlan {
            launch: ProviderLaunchSpec {
                executable: spec.executable,
                args: spec.args,
                cwd: spec.cwd.into(),
                env: spec.env,
                transport: if matches!(spec.transport, Some(providers::Terminal::Pipe)) {
                    Transport::Pipe
                } else {
                    Transport::Pty
                },
                sensitive_arg_indexes: spec.sensitive_arg_indexes,
            },
            files,
        })
    }
    fn clean(&self, spec: &mut providers::ProviderLaunchSpec) -> Result<()> {
        spec.env.retain(|k, _| allowed(k));
        let args = &mut spec.args;
        if spec.executable == "claude" {
            let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
            let settings = json!({"hooks":{"SessionStart":[{"matcher":"startup|resume|clear|compact","hooks":[{"type":"command","command":"node /opt/cyberdeck/native-binding.mjs"}]}]}});
            args.splice(end..end, ["--settings".into(), encode(&settings)?]);
        } else if spec.executable == "codex"
            && let Some(sandbox) = args.iter().position(|a| a == "-s")
        {
            if args[sandbox + 1] == "read-only" {
                args.splice(0..0, ["--enable".into(), "use_legacy_landlock".into()]);
            } else if self.container_isolation && args[sandbox + 1] == "workspace-write" {
                let approval = args
                    .iter()
                    .position(|a| a == "-a")
                    .ok_or_else(|| err("CONTAINER_CODEX_APPROVAL_POLICY_MISSING"))?;
                args[sandbox + 1] = "danger-full-access".into();
                args[approval + 1] = "never".into();
            }
        }
        Ok(())
    }
}
impl ProviderSessionAdapter for ContainerProviderAdapter {
    fn id(&self) -> &str {
        self.host.id()
    }
    fn build_draft(
        &self,
        record: &mut Value,
        prompt: Option<&str>,
        resume: bool,
    ) -> Result<LaunchPlan> {
        if record["executor"] != CONTAINER {
            // Host preparation mutates the launch draft (e.g. codexActorMarker).
            return self.host.build_draft(record, prompt, resume);
        }
        let mode = if resume {
            Launch::Resume
        } else {
            Launch::Start(prompt)
        };
        let plan = self.guest_plan(record, mode).map_err(launch_error)?;
        if self.id() == "claude" {
            record["approvalMode"] = "auto".into();
        }
        Ok(plan)
    }
    fn build_launch_spec(&self, r: &Value, prompt: Option<&str>) -> Result<LaunchPlan> {
        if r["executor"] == CONTAINER {
            self.guest_plan(r, Launch::Start(prompt))
                .map_err(launch_error)
        } else {
            self.host.build_launch_spec(r, prompt)
        }
    }
    fn build_resume_spec(&self, r: &Value) -> Result<LaunchPlan> {
        if r["executor"] == CONTAINER {
            self.guest_plan(r, Launch::Resume).map_err(launch_error)
        } else {
            self.host.build_resume_spec(r)
        }
    }
    fn prepare_launch<'a>(&'a self, r: &'a Value, p: &'a LaunchPlan) -> Task<'a> {
        if r["executor"] == CONTAINER {
            Box::pin(async { Ok(()) })
        } else {
            self.host.prepare_launch(r, p)
        }
    }
    fn cleanup_launch<'a>(&'a self, r: &'a Value) -> Task<'a> {
        if r["executor"] == CONTAINER {
            Box::pin(async { Ok(()) })
        } else {
            self.host.cleanup_launch(r)
        }
    }
    fn validate_sandbox(&self, record: &Value) -> Result<()> {
        if record["executor"] == CONTAINER && record["kind"] != "orchestrator" {
            // The guest builder and executor validate the actual mount.
            return Ok(());
        }
        self.host.validate_sandbox(record)
    }
    fn verify_launch<'a>(&'a self, terminal: &'a dyn ProviderSessionTerminal) -> Task<'a> {
        self.host.verify_launch(terminal)
    }
    fn defer_initial_prompt(&self, r: &Value) -> bool {
        self.host.defer_initial_prompt(r)
    }
    fn initialize_session<'a>(
        &'a self,
        r: &'a Value,
        t: &'a dyn ProviderSessionTerminal,
    ) -> Task<'a> {
        self.host.initialize_session(r, t)
    }
    fn submit_input(&self, message: &str, r: &Value) -> Result<Bytes> {
        if r["executor"] == CONTAINER {
            self.host
                .submit_input(&format!("\x1b[200~{message}\x1b[201~"), r)
        } else {
            self.host.submit_input(message, r)
        }
    }
    fn submit_key(&self) -> Bytes {
        self.host.submit_key()
    }
    fn submit_input_to_terminal<'a>(
        &'a self,
        message: &'a str,
        r: &'a Value,
        t: &'a dyn ProviderSessionTerminal,
    ) -> Task<'a> {
        self.host.submit_input_to_terminal(message, r, t)
    }
}
