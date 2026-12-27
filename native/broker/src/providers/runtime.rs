//! Adapt each provider's command builder to the one process contract. All
//! synchronous plan work runs on the launch coordinator's blocking worker.
use super::{
    Launch, ProviderError,
    antigravity::{AntigravityProviderAdapter, workspace_trust::AntigravityWorkspaceTrust},
    claude::{ClaudeProviderAdapter, trust::ClaudeWorkspaceTrust},
    codex::{
        effective_instructions::read_codex_developer_instructions,
        orchestrator_home::CodexOrchestratorHome, workspace_trust::CodexWorkspaceTrust,
    },
    codex_adapter::{CodexProviderAdapter, RemoteLauncher},
    commands,
    cursor::{CursorProviderAdapter, input},
    ext,
};
use crate::runtime::contract::*;
use bytes::Bytes;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

impl From<ProviderError> for RegistryError {
    fn from(e: ProviderError) -> Self {
        Self::new(e.code.unwrap_or("INTERNAL_ERROR"), e.message)
    }
}
fn store_error(e: ProviderError) -> crate::store::StoreError {
    super::error(e.code.unwrap_or("INTERNAL_ERROR"), e.message)
}
fn native(plan: super::Result<super::LaunchPlan>) -> Result<LaunchPlan> {
    let super::LaunchPlan { spec, files } =
        plan.map_err(|e| RegistryError::new(e.code(), e.to_string()))?;
    Ok(LaunchPlan {
        launch: ProviderLaunchSpec {
            executable: spec.executable,
            args: spec.args,
            cwd: spec.cwd.into(),
            env: spec.env,
            transport: if spec.transport == Some(super::Terminal::Pipe) {
                Transport::Pipe
            } else {
                Transport::Pty
            },
            sensitive_arg_indexes: spec.sensitive_arg_indexes,
        },
        files: files
            .into_iter()
            .map(|f| LaunchFile {
                path: f.path,
                body: f.contents.into(),
                mode: f.mode,
            })
            .collect(),
    })
}

pub(crate) fn spec(launch: &ProviderLaunchSpec) -> super::ProviderLaunchSpec {
    super::ProviderLaunchSpec {
        executable: launch.executable.clone(),
        args: launch.args.clone(),
        cwd: launch.cwd.to_string_lossy().into(),
        env: launch.env.clone(),
        transport: Some(if launch.transport == Transport::Pipe {
            super::Terminal::Pipe
        } else {
            super::Terminal::Pty
        }),
        sensitive_arg_indexes: launch.sensitive_arg_indexes.clone(),
    }
}

macro_rules! native_plans {
    ($id:literal) => {
        fn id(&self) -> &str {
            $id
        }
        fn build_launch_spec(&self, record: &Value, prompt: Option<&str>) -> Result<LaunchPlan> {
            native(self.plan(&mut record.clone(), Launch::Start(prompt)))
        }
        fn build_resume_spec(&self, record: &Value) -> Result<LaunchPlan> {
            native(self.plan(&mut record.clone(), Launch::Resume))
        }
        fn build_draft(
            &self,
            record: &mut Value,
            prompt: Option<&str>,
            resume: bool,
        ) -> Result<LaunchPlan> {
            native(self.plan(
                record,
                if resume {
                    Launch::Resume
                } else {
                    Launch::Start(prompt)
                },
            ))
        }
    };
}
impl ProviderSessionAdapter for ClaudeProviderAdapter {
    native_plans!("claude");
    fn validate_sandbox(&self, record: &Value) -> Result<()> {
        super::permissions::claude_mode(record["sandbox"].as_str().unwrap_or("read-only"), false)
            .map(|_| ())
            .map_err(|e| RegistryError::new(e.code(), e.to_string()))
    }
    fn verify_launch<'a>(&'a self, terminal: &'a dyn ProviderSessionTerminal) -> Task<'a> {
        Box::pin(super::claude::verify_auto::verify(terminal))
    }
    fn defer_initial_prompt(&self, _: &Value) -> bool {
        true
    }
    fn submit_input_to_terminal<'a>(
        &'a self,
        message: &'a str,
        record: &'a Value,
        terminal: &'a dyn ProviderSessionTerminal,
    ) -> Task<'a> {
        Box::pin(async move {
            if message.contains('\x1b') {
                return Err(RegistryError::new(
                    "INVALID_REQUEST",
                    "Claude initial prompt contains terminal escapes",
                ));
            }
            self.verify_launch(terminal).await?;
            terminal.write(self.submit_input(&format!("\x1b[200~{message}\x1b[201~"), record)?)
        })
    }
    fn cleanup_launch<'a>(&'a self, record: &'a Value) -> Task<'a> {
        let files = super::SessionLaunchFiles(self.launch_files.0.clone());
        let id = record["id"].as_str().unwrap_or_default().to_owned();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || files.remove(&id))
                .await
                .map_err(std::io::Error::other)?
                .map_err(|e| RegistryError::new(e.code(), e.to_string()))
        })
    }
}
impl ProviderSessionAdapter for CodexProviderAdapter {
    native_plans!("codex");
}

impl From<ext::LaunchSpec> for LaunchPlan {
    fn from(spec: ext::LaunchSpec) -> Self {
        Self {
            launch: ProviderLaunchSpec {
                executable: spec.executable,
                args: spec.args,
                cwd: spec.cwd.into(),
                env: spec.env,
                transport: if spec.transport == Some("pipe") {
                    Transport::Pipe
                } else {
                    Transport::Pty
                },
                sensitive_arg_indexes: spec.sensitive_arg_indexes,
            },
            files: Vec::new(),
        }
    }
}
macro_rules! interactive_plans {
    ($id:literal) => {
        fn id(&self) -> &str {
            $id
        }
        fn build_launch_spec(&self, s: &Value, prompt: Option<&str>) -> Result<LaunchPlan> {
            Ok(self.build_launch_spec(s, prompt)?.into())
        }
        fn build_resume_spec(&self, s: &Value) -> Result<LaunchPlan> {
            Ok(self.build_resume_spec(s)?.into())
        }
    };
}
impl ProviderSessionAdapter for ext::grok::GrokProviderAdapter {
    interactive_plans!("grok");
    fn prepare_launch<'a>(&'a self, s: &'a Value, _: &'a LaunchPlan) -> Task<'a> {
        Box::pin(async move { Ok(self.prepare_launch(s).await?) })
    }
    fn cleanup_launch<'a>(&'a self, s: &'a Value) -> Task<'a> {
        Box::pin(async move { Ok(self.cleanup_launch(s).await?) })
    }
}
impl ProviderSessionAdapter for AntigravityProviderAdapter {
    interactive_plans!("antigravity");
    fn prepare_launch<'a>(&'a self, s: &'a Value, _: &'a LaunchPlan) -> Task<'a> {
        Box::pin(async move { Ok(self.prepare_launch(s).await?) })
    }
    fn cleanup_launch<'a>(&'a self, s: &'a Value) -> Task<'a> {
        Box::pin(async move { Ok(self.cleanup_launch(s).await?) })
    }
    fn defer_initial_prompt(&self, s: &Value) -> bool {
        self.remote_control(s)
    }
    fn submit_input_to_terminal<'a>(
        &'a self,
        message: &'a str,
        s: &'a Value,
        terminal: &'a dyn ProviderSessionTerminal,
    ) -> Task<'a> {
        Box::pin(async move {
            if !self.remote_control(s) {
                return terminal.write(self.submit_input(message).into());
            }
            if message.contains('\x1b') {
                return Err(RegistryError::new(
                    "INVALID_REQUEST",
                    "Antigravity initial prompt contains terminal escapes",
                ));
            }
            super::antigravity::remote_start::wait(terminal).await?;
            terminal.write(
                self.submit_input(&format!("\x1b[200~{message}\x1b[201~"))
                    .into(),
            )
        })
    }
}

// Cursor's verifier uses byte offsets into snapshots across paced writes.
struct Terminal<'a> {
    handle: &'a dyn ProviderSessionTerminal,
    snapshot: Bytes,
}
impl<'a> Terminal<'a> {
    fn new(handle: &'a dyn ProviderSessionTerminal) -> Self {
        Self {
            handle,
            snapshot: handle.snapshot(),
        }
    }
}
impl input::ProviderSessionTerminal for Terminal<'_> {
    fn snapshot(&self) -> &[u8] {
        &self.snapshot
    }
    fn write(&mut self, bytes: &[u8]) -> ext::Result<()> {
        self.handle
            .write(Bytes::copy_from_slice(bytes))
            .map_err(|e| ProviderError {
                code: Some(e.code),
                message: e.message,
            })
    }
    async fn wait(&mut self, duration: Duration) -> ext::Result<()> {
        self.handle.wait(duration.as_millis() as u64).await;
        self.snapshot = self.handle.snapshot();
        Ok(())
    }
}
impl ProviderSessionAdapter for CursorProviderAdapter {
    interactive_plans!("cursor");
    fn defer_initial_prompt(&self, s: &Value) -> bool {
        self.defer_initial_prompt(s)
    }
    fn prepare_launch<'a>(&'a self, s: &'a Value, plan: &'a LaunchPlan) -> Task<'a> {
        Box::pin(async move {
            let spec = spec(&plan.launch);
            let launch = ext::LaunchSpec {
                executable: spec.executable,
                args: spec.args,
                cwd: spec.cwd,
                env: spec.env,
                transport: (plan.launch.transport == Transport::Pipe).then_some("pipe"),
                sensitive_arg_indexes: spec.sensitive_arg_indexes,
                stdin: None,
            };
            Ok(self.prepare_launch(s, &launch).await?)
        })
    }
    fn cleanup_launch<'a>(&'a self, s: &'a Value) -> Task<'a> {
        Box::pin(async move { Ok(self.cleanup_launch(s).await?) })
    }
    fn initialize_session<'a>(
        &'a self,
        s: &'a Value,
        t: &'a dyn ProviderSessionTerminal,
    ) -> Task<'a> {
        Box::pin(async move { Ok(self.initialize_session(s, &mut Terminal::new(t)).await?) })
    }
    fn submit_input_to_terminal<'a>(
        &'a self,
        message: &'a str,
        _: &'a Value,
        t: &'a dyn ProviderSessionTerminal,
    ) -> Task<'a> {
        Box::pin(async move {
            Ok(self
                .submit_input_to_terminal(message, &mut Terminal::new(t))
                .await?)
        })
    }
}

impl commands::CodexOrchestratorHome for CodexOrchestratorHome {
    fn directory(&self) -> &str {
        self.directory.to_str().expect("UTF8 Codex home")
    }
    fn prepare(&self) -> super::Result<()> {
        self.prepare().map_err(store_error)
    }
}

struct Runner;
impl commands::CommandRunner for Runner {
    fn run(
        &self,
        request: commands::CommandRequest<'_>,
    ) -> std::result::Result<String, commands::CommandFailure> {
        commands::HostCommandRunner(tokio::runtime::Handle::current()).run(request)
    }
}

// Packaged and development binaries have different locations. Never resolve a
// helper relative to the session cwd (which is controlled by the request).
fn distribution() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors() {
            if dir.file_name().is_some_and(|f| f == "native")
                && let Some(base) = dir.parent()
            {
                return if base.ends_with("dist") {
                    base.into()
                } else {
                    base.join("dist")
                };
            }
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist")
}
/// The writers call this inside their serialized read/modify/write, only
/// when an exact entry would actually change. A request is not a receipt.
fn host_trust(
    state: &Path,
    provider: &str,
    cwd: &str,
    settings: &Path,
    allows: &dyn Fn(&str) -> bool,
    write: impl FnOnce(&mut dyn FnMut(&Path) -> super::Result<bool>) -> super::Result<()>,
) -> super::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let safe_file = || match settings.symlink_metadata() {
        Ok(meta) => {
            meta.is_file() && meta.nlink() == 1 && meta.uid() == nix::unistd::getuid().as_raw()
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    if !allows(cwd) || !safe_file() {
        return Ok(());
    }
    let request = uuid::Uuid::new_v4().to_string();
    let journal = crate::store::Journal::new(state);
    let event = |kind: &str, status: &str| {
        journal.append(&serde_json::json!({
        "id": uuid::Uuid::new_v4(), "type":kind, "occurredAt":crate::runtime::timestamp(),
        "data":{"requestId":request,"cwd":cwd,"provider":provider,"method":"provision","status":status}
    }))
    };
    let mut requested = false;
    let mut approved = false;
    let result = write(&mut |path| {
        if path.to_str() != Some(cwd) || requested {
            return Ok(false);
        }
        event("workspace.trust.requested", "requested")?;
        requested = true;
        approved = allows(cwd) && safe_file();
        Ok(approved)
    });
    if requested {
        event(
            "workspace.trust.result",
            if result.is_err() {
                "uncertain"
            } else if approved {
                "written"
            } else {
                "refused"
            },
        )?;
    }
    result
}

#[cfg(test)]
#[test]
fn compact_trust_provision_is_checked_and_journaled_once() {
    use std::{cell::Cell, fs};
    for provider in ["claude", "codex"] {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        let path = state.join("settings.fixture");
        let repo = fs::canonicalize(state).unwrap().join("repo");
        fs::create_dir(&repo).unwrap();
        let cwd = repo.to_str().unwrap();
        let claude = ClaudeWorkspaceTrust::new(path.clone());
        let codex = CodexWorkspaceTrust::new(path.clone());
        let run = |allows: &dyn Fn(&str) -> bool| {
            host_trust(state, provider, cwd, &path, allows, |guard| {
                if provider == "claude" {
                    claude
                        .trust_guarded(cwd, |p| Ok(p.into()), |p| guard(Path::new(p)))
                        .map(drop)
                } else {
                    codex
                        .trust_guarded(&repo, Path::canonicalize, |p| Ok(guard(p)?))
                        .map(drop)
                        .map_err(store_error)
                }
            })
        };
        run(&|_| false).unwrap();
        assert!(!path.exists());
        let events = state.join("events.jsonl");
        assert!(!events.exists());
        fs::create_dir(&events).unwrap();
        assert!(run(&|_| true).is_err());
        fs::remove_dir(&events).unwrap();
        assert!(!path.exists());
        let revoked = Cell::new(false);
        run(&|_| !revoked.replace(true)).unwrap();
        assert!(!path.exists());
        for _ in 0..2 {
            run(&|dir| dir == cwd).unwrap();
        }
        let body = fs::read_to_string(path).unwrap();
        assert_eq!(body.matches(cwd).count(), 1);
        assert!(body.contains(if provider == "claude" {
            "\"hasTrustDialogAccepted\": true"
        } else {
            "trust_level = \"trusted\""
        }));
        let journal = fs::read_to_string(events).unwrap();
        assert_eq!(journal.matches("workspace.trust.requested").count(), 2);
        assert_eq!(journal.matches("\"status\":\"refused\"").count(), 1);
        assert_eq!(journal.matches("\"status\":\"written\"").count(), 1);
    }
}

pub fn register_providers(
    registry: &RegistryHandle,
    root: &Path,
    home: &Path,
    allows: Arc<dyn Fn(&str) -> bool + Send + Sync>,
) -> Result<()> {
    let source = ext::source_environment();
    let codex_dir = source
        .get("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let isolated = Arc::new(CodexOrchestratorHome::new(&codex_dir)?);
    let codex_trust = CodexWorkspaceTrust::new(isolated.source_directory.join("config.toml"));
    let claude_trust = ClaudeWorkspaceTrust::new(home.join(".claude.json"));
    let dist = distribution().join("src");
    let node_path = source
        .get("PATH")
        .and_then(|path| {
            std::env::split_paths(path)
                .filter(|p| p.is_absolute())
                .map(|p| p.join("node"))
                .find(|p| p.is_file())
        })
        .map_or_else(|| "node".into(), |p| p.to_string_lossy().into_owned());
    let cli_path = dist.join("cli.js").to_string_lossy().into_owned();
    let mcp = super::CyberdeckMcpLaunch {
        node_path: node_path.clone(),
        cli_path: cli_path.clone(),
    };
    let state_directory = Some(root.to_string_lossy().into_owned());
    let mut claude = ClaudeProviderAdapter::new(source.clone(), home.into(), root.into());
    claude.mcp = Some(mcp.clone());
    claude.state_directory = state_directory.clone();
    let grant = allows.clone();
    let state = root.to_owned();
    claude.workspace_trust = Some(Arc::new(move |cwd| {
        host_trust(
            &state,
            "claude",
            cwd,
            &claude_trust.settings_path,
            &*grant,
            |authorize| {
                claude_trust
                    .trust_guarded(
                        cwd,
                        |p| Ok(Path::new(p).canonicalize()?.to_string_lossy().into_owned()),
                        |p| authorize(Path::new(p)),
                    )
                    .map(drop)
            },
        )
    }));
    registry.register_adapter(Arc::new(claude));
    let state = root.to_owned();
    registry.register_adapter(Arc::new(CodexProviderAdapter {
        source: source.clone(),
        home: home.into(),
        sessions_directory: Some(codex_dir.join("sessions")),
        conversations_directory: Some(root.join("threads/codex-conversations")),
        native_session_id: None,
        mcp: Some(mcp),
        runner: Arc::new(Runner),
        remote: RemoteLauncher {
            path: dist
                .join("providers/codex/remote-mcp-launch.js")
                .to_string_lossy()
                .into_owned(),
            node_path: node_path.clone(),
            tsx: None,
        },
        orchestrator_home: Some(isolated),
        workspace_trust: Some(Arc::new(move |cwd| {
            host_trust(
                &state,
                "codex",
                cwd,
                &codex_trust.config_path,
                &*allows,
                |authorize| {
                    codex_trust
                        .trust_guarded(Path::new(cwd), Path::canonicalize, |p| Ok(authorize(p)?))
                        .map(drop)
                        .map_err(store_error)
                },
            )
        })),
        read_instructions: Arc::new(|cwd, env| {
            tokio::runtime::Handle::current()
                .block_on(read_codex_developer_instructions(
                    Path::new(cwd),
                    env,
                    &Default::default(),
                ))
                .map_err(store_error)
        }),
    }));
    let cursor_mcp = ext::CyberdeckMcpLaunch {
        node_path: node_path.clone(),
        cli_path: cli_path.clone(),
    };
    registry.register_adapter(Arc::new(CursorProviderAdapter {
        source: source.clone(),
        state_directory: state_directory.clone(),
        mcp: Some(cursor_mcp.clone()),
        ..Default::default()
    }));
    registry.register_adapter(Arc::new(ext::grok::GrokProviderAdapter {
        source: source.clone(),
        mcp: cursor_mcp.clone(),
        state_directory: root.into(),
        directory: None,
    }));
    registry.register_adapter(Arc::new(AntigravityProviderAdapter {
        source,
        workspace_trust: Arc::new(AntigravityWorkspaceTrust::for_home(home)),
        mcp: Some(cursor_mcp),
        state_directory,
        directory: None,
    }));
    Ok(())
}
