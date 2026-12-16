use super::super::{Environment, LaunchSpec, ProviderError, Result, blocking, field, session_env};
use super::{commands, workspace_trust::AntigravityWorkspaceTrust};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

pub struct AntigravityProviderAdapter {
    pub source: Environment,
    pub workspace_trust: Arc<AntigravityWorkspaceTrust>,
}
impl super::super::ProviderSessionAdapter for AntigravityProviderAdapter {
    const ID: &'static str = "antigravity";
    fn build_launch_spec(&self, s: &Value, prompt: Option<&str>) -> Result<LaunchSpec> {
        self.build_launch_spec(s, prompt)
    }
    fn build_resume_spec(&self, s: &Value) -> Result<LaunchSpec> {
        self.build_resume_spec(s)
    }
    async fn prepare_launch(&self, s: &Value, _spec: &LaunchSpec) -> Result<()> {
        self.prepare_launch(s).await
    }
}
impl AntigravityProviderAdapter {
    pub fn build_launch_spec(&self, session: &Value, prompt: Option<&str>) -> Result<LaunchSpec> {
        if session["approvalMode"] == "auto" {
            return Err(ProviderError::coded(
                "APPROVAL_MODE_NOT_SUPPORTED",
                "antigravity does not support Cyberdeck approval mode auto",
            ));
        }
        let mut spec = commands::build_interactive_command(session, &self.source, prompt)?;
        spec.env = session_env(&self.source, &spec.cwd, session);
        Ok(spec)
    }
    pub fn build_resume_spec(&self, _session: &Value) -> Result<LaunchSpec> {
        Err(ProviderError::resume("antigravity"))
    }
    pub async fn prepare_launch(&self, session: &Value) -> Result<()> {
        let cwd = PathBuf::from(field(session, "cwd")?);
        let trust = self.workspace_trust.clone();
        blocking(move || trust.trust(&cwd).map(drop)).await
    }
    pub fn submit_input(&self, message: &str) -> Vec<u8> {
        format!("{}\r", crate::jsjson::node_utf8(message)).into_bytes()
    }
}
