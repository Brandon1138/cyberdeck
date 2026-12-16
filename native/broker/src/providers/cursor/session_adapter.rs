use super::super::{
    CyberdeckMcpLaunch, Environment, LaunchSpec, ProviderError, Result, blocking, field,
    session_env, source_environment,
};
use super::{
    commands,
    input::{self, ProviderSessionTerminal},
    mcp_hosting::{self, HostPaths},
    mcp_isolation,
    run_everything::{self, Timing},
};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub struct CursorProviderAdapter {
    pub source: Environment,
    pub directory: PathBuf,
    pub mcp: Option<CyberdeckMcpLaunch>,
    pub state_directory: Option<String>,
    pub timing: Timing,
    pub input_commit_delay: Option<Duration>,
}
impl super::super::ProviderSessionAdapter for CursorProviderAdapter {
    const ID: &'static str = "cursor";
    fn build_launch_spec(&self, s: &Value, prompt: Option<&str>) -> Result<LaunchSpec> {
        self.build_launch_spec(s, prompt)
    }
    fn build_resume_spec(&self, s: &Value) -> Result<LaunchSpec> {
        self.build_resume_spec(s)
    }
    async fn prepare_launch(&self, s: &Value, spec: &LaunchSpec) -> Result<()> {
        self.prepare_launch(s, spec).await
    }
    async fn cleanup_launch(&self, s: &Value) -> Result<()> {
        self.cleanup_launch(s).await
    }
    fn defer_initial_prompt(&self, s: &Value) -> bool {
        self.defer_initial_prompt(s)
    }
}
impl Default for CursorProviderAdapter {
    fn default() -> Self {
        Self {
            source: source_environment(),
            directory: std::env::temp_dir()
                .join(format!("cyberdeck-{}/launch", nix::unistd::getuid())),
            mcp: None,
            state_directory: None,
            timing: Timing::default(),
            input_commit_delay: None,
        }
    }
}
fn automatic(session: &Value) -> bool {
    session["sandbox"] == "workspace-write" && session["approvalMode"] == "auto"
}
impl CursorProviderAdapter {
    pub fn build_launch_spec(&self, s: &Value, prompt: Option<&str>) -> Result<LaunchSpec> {
        if s.get("effort").is_some() {
            return Err(ProviderError::coded(
                "PROVIDER_EFFORT_UNSUPPORTED",
                "cursor does not expose a verified reasoning-effort option",
            ));
        }
        if s["profile"] != "scout" {
            return self.interactive(s, prompt);
        }
        let prompt = prompt.ok_or_else(|| {
            ProviderError::new("Headless Cursor Scout launch requires its complete initial prompt")
        })?;
        let mut spec = commands::build_scout_command(s, prompt, &self.source)?;
        if let Some(scout) = s.get("scout") {
            let drop_box = field(scout, "dropBoxPath")?;
            for (key, dir) in mcp_isolation::SCRATCH {
                spec.env.insert(
                    key.into(),
                    Path::new(drop_box).join(dir).to_string_lossy().into_owned(),
                );
            }
            spec.env
                .insert("CYBERDECK_SCOUT_DROP_BOX".into(), drop_box.into());
            spec.env.insert(
                "CYBERDECK_SCOUT_REPORT_PATH".into(),
                field(scout, "reportPath")?.into(),
            );
        }
        Ok(spec)
    }
    pub fn build_resume_spec(&self, s: &Value) -> Result<LaunchSpec> {
        if s["profile"] == "scout" {
            return Err(ProviderError::resume("cursor"));
        }
        let id = field(s, "id")?;
        if !s["launchRecord"]["args"]
            .as_array()
            .is_some_and(|args| args.iter().any(|v| v == id))
        {
            return Err(ProviderError::coded(
                "SESSION_RESUME_UNAVAILABLE",
                format!(
                    "Cursor session {id} was launched without a bound chat id; rebind to continue"
                ),
            ));
        }
        self.interactive(s, None)
    }
    fn interactive(&self, s: &Value, prompt: Option<&str>) -> Result<LaunchSpec> {
        let id = field(s, "id")?;
        let paths = if self.mcp.is_some() && s.get("kind").is_some() {
            Some(HostPaths::new(&self.directory, id)?)
        } else {
            None
        };
        let plugin = paths.as_ref().map(|p| p.plugin_directory.to_string_lossy());
        let mut spec = commands::build_interactive_command(
            s,
            &self.source,
            prompt,
            Some(id),
            plugin.as_deref(),
        )?;
        spec.env = session_env(&self.source, &spec.cwd, s);
        if let Some(p) = paths {
            spec.env.insert(
                "CURSOR_CONFIG_DIR".into(),
                p.config_directory.to_string_lossy().into_owned(),
            );
        }
        Ok(spec)
    }
    pub async fn prepare_launch(&self, s: &Value, spec: &LaunchSpec) -> Result<()> {
        if s["profile"] == "scout" {
            return mcp_isolation::isolate_scout_mcp(s, spec).await;
        }
        let id = field(s, "id")?.to_owned();
        let paths = HostPaths::new(&self.directory, &id)?;
        let mcp = self.mcp.clone().filter(|_| s.get("kind").is_some());
        let state = self
            .state_directory
            .clone()
            .filter(|_| s["kind"] == "orchestrator");
        blocking(move || {
            if let Some(m) = &mcp {
                mcp_hosting::write_host(&paths, &id, m)?;
            }
            mcp_hosting::write_notice_hooks(&paths, &id, mcp.as_ref(), state.as_deref())
        })
        .await
    }
    pub async fn cleanup_launch(&self, s: &Value) -> Result<()> {
        if s["profile"] != "scout" {
            let root = HostPaths::new(&self.directory, field(s, "id")?)?.root;
            crate::store::files::optional(tokio::fs::remove_dir_all(root).await)?;
        }
        Ok(())
    }
    pub fn defer_initial_prompt(&self, s: &Value) -> bool {
        s["profile"] != "scout" && (automatic(s) || s.get("providerInstructions").is_some())
    }
    pub async fn initialize_session(
        &self,
        s: &Value,
        terminal: &mut impl ProviderSessionTerminal,
    ) -> Result<()> {
        if s["profile"] == "scout" {
            return Ok(());
        }
        if automatic(s) {
            run_everything::enable(terminal, self.timing).await?;
        }
        if let Some(text) = s["providerInstructions"].as_str() {
            self.submit_input_to_terminal(text, terminal).await?;
        }
        Ok(())
    }
    pub async fn submit_input_to_terminal(
        &self,
        text: &str,
        terminal: &mut impl ProviderSessionTerminal,
    ) -> Result<()> {
        input::submit_pasted_input(terminal, text, self.input_commit_delay).await
    }
}
