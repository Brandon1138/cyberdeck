//! Grok Build 2 uses ACP. Keep MCP registration per session and leave the
//! operator's Grok home, project settings, and former Cursor profiles alone.
use super::{
    CyberdeckMcpLaunch, Environment, LaunchSpec, ProviderError, Result, blocking, field,
    session_env,
};
use crate::store::files;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub struct GrokProviderAdapter {
    pub source: Environment,
    pub mcp: CyberdeckMcpLaunch,
    pub state_directory: PathBuf,
    pub directory: Option<PathBuf>,
}

impl GrokProviderAdapter {
    fn paths(&self, session: &Value) -> Result<(PathBuf, PathBuf)> {
        let id = field(session, "id")?;
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return Err(ProviderError::new("Invalid Grok Build session ID"));
        }
        let directory = self.directory.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("cyberdeck-{}/launch", nix::unistd::getuid()))
        });
        Ok((
            directory.join(id).join("grok.json"),
            self.state_directory
                .join("grok/bindings")
                .join(format!("{id}.json")),
        ))
    }

    fn validate(&self, s: &Value) -> Result<()> {
        if s["provider"] != "grok"
            || !matches!(s["sandbox"].as_str(), Some("read-only" | "workspace-write"))
            || [s.get("writableRoots"), s["workspace"].get("writableRoots")]
                .into_iter()
                .flatten()
                .any(|v| !v.as_array().is_some_and(Vec::is_empty))
        {
            return Err(ProviderError::coded(
                "PROVIDER_SANDBOX_UNSUPPORTED",
                "Grok Build requires a single host workspace",
            ));
        }
        if let Some(effort) = s.get("effort")
            && (!s["model"].is_string()
                || !matches!(
                    effort.as_str(),
                    Some("low" | "medium" | "high" | "xhigh" | "max" | "ultra" | "persistent")
                ))
        {
            return Err(ProviderError::coded(
                "PROVIDER_EFFORT_UNSUPPORTED",
                "Choose a listed Grok Build model and a matching reasoning effort",
            ));
        }
        if s.get("approvalMode").is_some() && s["approvalMode"] != "prompt" {
            return Err(ProviderError::coded(
                "APPROVAL_MODE_NOT_SUPPORTED",
                "Grok Build requires interactive approval",
            ));
        }
        if !s["model"].as_str().is_some_and(|id| {
            !matches!(id, "default" | "constructor" | "prototype")
                && super::super::models::valid(id)
        }) {
            return Err(ProviderError::coded(
                "MODEL_ID_NOT_CANONICAL",
                "Choose an exact Grok Build model ID",
            ));
        }
        Ok(())
    }

    fn spec(&self, s: &Value, prompt: Option<&str>, resume: bool) -> Result<LaunchSpec> {
        self.validate(s)?;
        let cwd = field(s, "cwd")?.to_owned();
        let (config, binding) = self.paths(s)?;
        if resume {
            let b: Value = fs::read(&binding)
                .ok()
                .filter(|v| v.len() <= 16_384)
                .and_then(|v| serde_json::from_slice(&v).ok())
                .ok_or_else(|| ProviderError::resume("grok"))?;
            if b["id"] != s["id"]
                || b["cwd"] != cwd
                || b["sandbox"] != s["sandbox"]
                || b["model"] != s["model"]
                || b["effort"] != s["effort"]
                || b["kind"] != s["kind"]
                || !b["nativeSessionId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
            {
                return Err(ProviderError::resume("grok"));
            }
        }
        let host = Path::new(&self.mcp.cli_path)
            .with_file_name("providers")
            .join("grok/host.js");
        let mut args = vec![
            host.to_string_lossy().into_owned(),
            config.to_string_lossy().into_owned(),
            if resume {
                "resume".into()
            } else {
                "new".into()
            },
        ];
        let mut sensitive_arg_indexes = vec![];
        if let Some(prompt) = prompt {
            sensitive_arg_indexes.push(args.len());
            args.push(prompt.into());
        }
        Ok(LaunchSpec {
            executable: self.mcp.node_path.clone(),
            args,
            env: session_env(&self.source, &cwd, s),
            cwd,
            transport: None,
            sensitive_arg_indexes,
            stdin: None,
        })
    }

    pub fn build_launch_spec(&self, s: &Value, prompt: Option<&str>) -> Result<LaunchSpec> {
        self.spec(s, prompt, false)
    }
    pub fn build_resume_spec(&self, s: &Value) -> Result<LaunchSpec> {
        self.spec(s, None, true)
    }

    pub async fn prepare_launch(&self, s: &Value) -> Result<()> {
        self.validate(s)?;
        let (config, binding) = self.paths(s)?;
        let id = field(s, "id")?;
        let mcp = s["kind"].as_str().map(|_| self.mcp.server(id));
        let mut body = json!({"id":id, "cwd":field(s, "cwd")?, "kind":s["kind"], "sandbox":s["sandbox"],
            "model":s["model"], "effort":s["effort"], "instructions":s["providerInstructions"], "binding":binding, "mcp":mcp, "reply":self.mcp.relay_server(s)});
        if s["kind"] == "orchestrator" {
            let generation = s["generation"].as_u64().unwrap_or(1);
            body["generation"] = generation.into();
            if generation == 1
                && let Some(instruction) = s.get("initialInstructionId")
            {
                body["initialInstructionId"] = instruction.clone();
            }
        }
        blocking(move || {
            files::ensure_private_directory(config.parent().unwrap())?;
            files::write_atomic_private_file(&config, body.to_string())?;
            Ok(())
        })
        .await
    }
    pub async fn cleanup_launch(&self, s: &Value) -> Result<()> {
        let (config, _) = self.paths(s)?;
        blocking(move || {
            files::optional(fs::remove_file(config))?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn actor_scoped_host_resumes_only_its_own_workspace_and_native_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = GrokProviderAdapter {
            source: Environment::new(),
            directory: Some(tmp.path().join("launch")),
            state_directory: tmp.path().join("state"),
            mcp: CyberdeckMcpLaunch {
                node_path: "/bin/node".into(),
                cli_path: "/pkg/src/cli.js".into(),
            },
        };
        let session = json!({"id":"g-test", "provider":"grok", "cwd":"/private/project", "approvalMode":"prompt",
            "model":"sample-1", "sandbox":"read-only", "kind":"orchestrator", "providerInstructions":"actor rules"});
        let spec = adapter.build_launch_spec(&session, Some("ask")).unwrap();
        assert_eq!(spec.args[0], "/pkg/src/providers/grok/host.js");
        assert_eq!(spec.sensitive_arg_indexes, [3]);
        assert_eq!(spec.args[2], "new");
        adapter.prepare_launch(&session).await.unwrap();
        let (path, binding) = adapter.paths(&session).unwrap();
        let config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            config["mcp"]["args"],
            json!(["/pkg/src/cli.js", "mcp", "--actor-session", "g-test"])
        );
        assert_eq!(config["instructions"], "actor rules");
        assert!(adapter.build_resume_spec(&session).is_err());
        let mut b = session.clone();
        b["nativeSessionId"] = "bound-id".into();
        files::ensure_private_directory(binding.parent().unwrap()).unwrap();
        files::write_atomic_private_file(&binding, b.to_string()).unwrap();
        adapter.cleanup_launch(&session).await.unwrap();
        assert!(!path.exists() && binding.exists());
        assert_eq!(
            adapter.build_resume_spec(&session).unwrap().args[2],
            "resume"
        );
        for (key, value) in [
            ("approvalMode", json!("auto")),
            ("effort", json!("guess")),
            ("model", json!("--unsafe")),
            ("id", json!("../another")),
            ("writableRoots", json!(["/outside"])),
        ] {
            let mut denied = session.clone();
            denied[key] = value;
            assert!(adapter.build_launch_spec(&denied, None).is_err(), "{key}");
        }
        let mut missing = session.clone();
        missing.as_object_mut().unwrap().remove("model");
        assert!(adapter.build_launch_spec(&missing, None).is_err());
        let mut explicit = session.clone();
        explicit["effort"] = "high".into();
        adapter.prepare_launch(&explicit).await.unwrap();
        let config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(config["effort"], "high");
        assert!(adapter.build_resume_spec(&explicit).is_err());
        for key in ["cwd", "model", "kind", "sandbox", "effort"] {
            let mut changed = session.clone();
            changed[key] = "changed".into();
            assert!(adapter.build_resume_spec(&changed).is_err(), "{key}");
        }
    }
}
