use super::super::{
    CyberdeckMcpLaunch, Environment, LaunchSpec, ProviderError, Result, blocking, field,
    session_env,
};
use super::{
    commands::{self, InteractiveOptions},
    mcp_hosting::{HostPaths, read_conversation_binding, write_hooks, write_host},
    workspace_trust::AntigravityWorkspaceTrust,
};
use crate::store::files;
use serde_json::Value;
use std::{fs, path::PathBuf, sync::Arc};

pub struct AntigravityProviderAdapter {
    pub source: Environment,
    pub workspace_trust: Arc<AntigravityWorkspaceTrust>,
    pub mcp: Option<CyberdeckMcpLaunch>,
    pub state_directory: Option<String>,
    pub directory: Option<PathBuf>,
}

impl AntigravityProviderAdapter {
    fn launch_dir(&self) -> PathBuf {
        self.directory.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("cyberdeck-{}/launch", nix::unistd::getuid()))
        })
    }

    fn hosts_mcp(&self, session: &Value) -> bool {
        self.mcp.is_some()
            && (session["kind"].as_str().is_some() || super::super::relay_workspace(session))
    }

    pub fn remote_control(&self, session: &Value) -> bool {
        self.hosts_mcp(session) && session["kind"] == "orchestrator"
    }

    fn interactive_spec(
        &self,
        session: &Value,
        prompt: Option<&str>,
        conversation_id: Option<&str>,
    ) -> Result<LaunchSpec> {
        if session["approvalMode"] == "auto" {
            return Err(ProviderError::coded(
                "APPROVAL_MODE_NOT_SUPPORTED",
                "antigravity does not support Cyberdeck approval mode auto",
            ));
        }
        let hosted = self.hosts_mcp(session);
        let paths = if hosted {
            Some(HostPaths::new(&self.launch_dir(), field(session, "id")?)?)
        } else {
            None
        };
        let host_dir = paths
            .as_ref()
            .map(|p| p.host_directory.to_string_lossy().into_owned());
        let settings = paths
            .as_ref()
            .map(|p| p.settings_path.to_string_lossy().into_owned());
        let mut spec = commands::build_interactive_command_with_options(
            session,
            &self.source,
            InteractiveOptions {
                prompt,
                conversation_id,
                host_directory: host_dir.as_deref(),
                settings_path: settings.as_deref(),
                remote_control: self.remote_control(session),
            },
        )?;
        spec.env = session_env(&self.source, &spec.cwd, session);
        Ok(spec)
    }

    pub fn build_launch_spec(&self, session: &Value, prompt: Option<&str>) -> Result<LaunchSpec> {
        self.interactive_spec(session, prompt, None)
    }

    pub fn build_resume_spec(&self, session: &Value) -> Result<LaunchSpec> {
        let id = field(session, "id")?;
        let cwd = field(session, "cwd")?;
        let binding = self
            .state_directory
            .as_deref()
            .and_then(|state| read_conversation_binding(state, id))
            .filter(|b| b["cwd"].as_str() == Some(cwd));
        let Some(binding) = binding else {
            return Err(ProviderError::resume("antigravity"));
        };
        let native_id = binding["nativeSessionId"]
            .as_str()
            .ok_or_else(|| ProviderError::resume("antigravity"))?;
        self.interactive_spec(session, None, Some(native_id))
    }

    pub async fn prepare_launch(&self, session: &Value) -> Result<()> {
        let cwd = PathBuf::from(field(session, "cwd")?);
        let trust = self.workspace_trust.clone();
        let hosted = self.hosts_mcp(session);
        let mcp = self.mcp.clone();
        let state = self.state_directory.clone();
        let launch_dir = self.launch_dir();
        let id = field(session, "id")?.to_owned();
        let session = session.clone();
        blocking(move || {
            trust.trust(&cwd)?;
            if hosted || state.is_some() {
                let paths = HostPaths::new(&launch_dir, &id)?;
                if hosted && let Some(mcp) = mcp.as_ref() {
                    write_host(&paths, &session, &id, mcp)?;
                }
                write_hooks(&paths, &session, &id, mcp.as_ref(), state.as_deref())?;
            }
            Ok(())
        })
        .await
    }

    pub async fn cleanup_launch(&self, session: &Value) -> Result<()> {
        let paths = HostPaths::new(&self.launch_dir(), field(session, "id")?)?;
        blocking(move || {
            files::optional(fs::remove_dir_all(paths.root))?;
            Ok(())
        })
        .await
    }

    pub fn submit_input(&self, message: &str) -> Vec<u8> {
        format!("{}\r", crate::jsjson::node_utf8(message)).into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn orchestrator_hosts_mcp_hooks_remote_control_and_bound_resume() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let work = root.join("work");
        fs::create_dir_all(&work).unwrap();
        let state = root.join("state");
        let launch = root.join("launch");
        let settings = root.join("agy-settings.json");
        let id = "11111111-1111-4111-8111-111111111111";
        let adapter = AntigravityProviderAdapter {
            source: Environment::from([
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), root.to_string_lossy().into_owned()),
            ]),
            workspace_trust: Arc::new(AntigravityWorkspaceTrust::new(settings)),
            mcp: Some(CyberdeckMcpLaunch {
                node_path: "/usr/local/bin/node".into(),
                cli_path: "/opt/cyberdeck/dist/src/cli.js".into(),
            }),
            state_directory: Some(state.to_string_lossy().into_owned()),
            directory: Some(launch.clone()),
        };
        let session = json!({
            "id": id,
            "provider": "antigravity",
            "cwd": work.to_string_lossy(),
            "sandbox": "read-only",
            "approvalMode": "prompt",
            "kind": "orchestrator",
            "model": "gemini-4-neon-xhigh",
            "effort": "xhigh",
            "providerInstructions": "You are a Cyberdeck orchestrator."
        });

        let spec = adapter.build_launch_spec(&session, Some("brief")).unwrap();
        assert_eq!(spec.executable, "agy");
        assert!(spec.args.contains(&"--no-server".to_owned()));
        assert!(spec.args.contains(&"--add-dir".to_owned()));
        assert!(spec.args.contains(&"--settings".to_owned()));
        assert!(spec.args.contains(&"--remote-control".to_owned()));
        assert!(spec.args.contains(&"xhigh".to_owned()));

        adapter.prepare_launch(&session).await.unwrap();
        let paths = HostPaths::new(&launch, id).unwrap();
        assert!(
            paths
                .host_directory
                .join(".agents/mcp_config.json")
                .is_file()
        );
        assert!(
            paths
                .host_directory
                .join(".agents/rules/AGENTS.md")
                .is_file()
        );
        assert!(paths.host_directory.join(".agents/hooks.json").is_file());
        assert!(paths.settings_path.is_file());
        assert!(spec.args.windows(2).any(|pair| pair == ["--mode", "auto"]));
        assert!(spec.args.contains(&"--sandbox".to_owned()));
        let read: Value = serde_json::from_slice(&fs::read(&paths.settings_path).unwrap()).unwrap();
        assert_eq!(read["enableTerminalSandbox"], true);
        assert_eq!(read["allowNonWorkspaceAccess"], false);
        assert_eq!(
            read["permissions"]["deny"],
            json!(["write_file(*)", "command(*)"])
        );
        assert_eq!(read["permissions"]["allow"], json!(["mcp(cyberdeck/*)"]));

        // Unbound resume fails closed.
        assert_eq!(
            adapter.build_resume_spec(&session).unwrap_err().code,
            Some("SESSION_RESUME_UNAVAILABLE")
        );

        // Write a valid binding and confirm --conversation resume works.
        let bindings = state.join("threads/antigravity-conversations");
        fs::create_dir_all(&bindings).unwrap();
        let transcript = root.join("transcript.jsonl");
        fs::write(
            &transcript,
            "{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-carbon-high\",\"created_at\":\"2026-12-18T16:20:00Z\"}\n",
        )
        .unwrap();
        fs::write(
            bindings.join(format!("{id}.json")),
            json!({
                "sessionId": id,
                "nativeSessionId": "conv-agy-999",
                "transcriptPath": transcript.to_string_lossy(),
                "cwd": work.to_string_lossy(),
                "observedAt": "2026-12-18T16:20:00Z"
            })
            .to_string(),
        )
        .unwrap();

        let resumed = adapter.build_resume_spec(&session).unwrap();
        assert_eq!(&resumed.args[0..2], ["--conversation", "conv-agy-999"]);
        assert!(resumed.args.contains(&"--remote-control".to_owned()));

        // Observed model reads the bound transcript cleanly.
        let observed = crate::store::native_telemetry::read_antigravity_observed_model(
            &state,
            id,
            work.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(observed["model"], "gemini-4-carbon-high");
        assert_eq!(observed["effort"], "high");

        let mut worker = session.clone();
        worker["kind"] = "worker".into();
        worker["sandbox"] = "workspace-write".into();
        worker["effort"] = "high".into();
        for model in ["gemini-4-neon-high", "claude-opus-5-5-high"] {
            worker["model"] = model.into();
            let launch = adapter
                .build_launch_spec(&worker, Some("edit the fixture"))
                .unwrap();
            adapter.prepare_launch(&worker).await.unwrap();
            let policy: Value =
                serde_json::from_slice(&fs::read(&paths.settings_path).unwrap()).unwrap();
            assert!(policy.get("agentMode").is_none());
            assert_eq!(policy["enableTerminalSandbox"], true);
            assert_eq!(policy["toolPermission"], "strict");
            assert_eq!(policy["allowNonWorkspaceAccess"], false);
            assert_eq!(policy["permissions"]["allow"], json!([]));
            assert_eq!(
                policy["permissions"]["ask"],
                json!(["write_file(*)", "command(*)"])
            );
            let args = launch.args;
            assert!(args.windows(2).any(|pair| pair == ["--mode", "auto"]));
            assert_eq!(args.iter().filter(|s| *s == "--mode").count(), 1);
            assert!(args.contains(&"--sandbox".into()));
            assert!(args.contains(&"--no-server".into()));
            assert!(args.contains(&model.to_owned()));
            assert_eq!(args.iter().filter(|s| *s == "--settings").count(), 1);
            let pos = args.iter().position(|v| v == "--settings").unwrap();
            assert_eq!(args[pos + 1], paths.settings_path.to_string_lossy());
            for flag in [
                "accept-edits",
                "--dangerously-skip-permissions",
                "--remote-control",
            ] {
                assert!(!args.iter().any(|arg| arg == flag));
            }
        }
        worker["approvalMode"] = "auto".into();
        assert!(adapter.build_launch_spec(&worker, Some("edit")).is_err());
        adapter.cleanup_launch(&session).await.unwrap();
        assert!(!paths.settings_path.exists());
    }
}
