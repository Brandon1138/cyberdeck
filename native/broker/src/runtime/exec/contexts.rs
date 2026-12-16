use super::*;
use crate::{
    providers::{claude::trust::ClaudeWorkspaceTrust, codex::workspace_trust::CodexWorkspaceTrust},
    runtime::gateway::{GatewayBinding, WorkerGateway},
};
use git::trusted_git;
use std::{fs, os::unix::fs::DirBuilderExt};
use workspace::{PrivateCloneProvisioner, read_selected_inputs};

pub trait TrustGrant: Send + Sync {
    fn allows<'a>(&'a self, source: &'a str) -> Task<'a, bool>;
}
pub trait ContainerContexts: Send + Sync {
    fn prepare<'a>(&'a self, input: &'a ExecutionLaunchInput) -> Task<'a, Value>;
    fn get<'a>(&'a self, r: &'a Value) -> Task<'a, Option<Value>>;
    fn release<'a>(&'a self, r: &'a Value) -> Task<'a>;
    fn revoke(&self, _id: &str) {}
}
#[derive(Clone)]
pub struct BrokerContainerContexts {
    pub root: PathBuf,
    pub config: Value,
    pub runner: Arc<dyn CommandRunner>,
    pub gateway: Arc<WorkerGateway>,
    pub port: u16,
    pub grant: Option<Arc<dyn TrustGrant>>,
}
pub(super) fn apply_workspace(record: &mut Value, ctx: &Value) {
    let ws = &ctx["workspace"];
    record["cwd"] = ws["hostPath"].clone();
    record["workspace"] = json!({"provisioning":"pre-provisioned","storage":"independent-clone","worktreePath":ws["hostPath"],"repositoryPath":ws["source"],"branch":ws["branch"],"baseRef":ws["baseCommit"],"writableRoots":[]});
}
pub(super) fn reporting_port(ctx: &Value) -> Result<u16> {
    text(&ctx["reportingUrl"])
        .strip_prefix("http://host.docker.internal:")
        .and_then(|s| s.strip_suffix("/v1/report"))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|p| *p > 0 && *p != 80)
        .ok_or_else(|| err("CONTAINER_GATEWAY_INVALID"))
}
fn context(mut ctx: Value) -> Result<Value> {
    let paths = [
        text(&ctx["workspace"]["hostPath"]),
        text(&ctx["hostState"]),
        text(&ctx["hostCredentials"]),
    ];
    if paths
        .iter()
        .enumerate()
        .any(|(i, p)| !Path::new(p).is_absolute() || paths[..i].contains(p))
    {
        return Err(err("CONTAINER_PATH_MAP_INVALID"));
    }
    reporting_port(&ctx)?;
    ctx["guest"] = json!({"workspace":"/workspace","home":"/home/worker","credentials":"/run/credentials","reportClient":"/opt/cyberdeck/report.mjs"});
    Ok(ctx)
}
fn trust(state: &Path, provider: &str) -> Result<()> {
    let refused = || err("CONTAINER_TRUST_PATH_REFUSED");
    if !state.symlink_metadata()?.is_dir() {
        return Err(refused());
    }
    let path = match provider {
        "claude" => state.join(".claude.json"),
        "codex" => {
            let dir = state.join(".codex");
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                other => other?,
            }
            if !dir.symlink_metadata()?.is_dir() {
                return Err(refused());
            }
            dir.join("config.toml")
        }
        _ => return Ok(()),
    };
    if files::optional(path.symlink_metadata())?.is_some_and(|m| !m.is_file()) {
        return Err(refused());
    }
    if provider == "claude" {
        ClaudeWorkspaceTrust::new(path)
            .trust_with("/workspace", |p| Ok(p.into()))
            .map_err(store_err)?;
    } else {
        CodexWorkspaceTrust::new(path)
            .trust_with(Path::new("/workspace"), |p| Ok(p.into()))
            .map_err(|e| RegistryError::new(e.code.unwrap_or("RUNTIME_ERROR"), e.message))?;
    }
    Ok(())
}
impl BrokerContainerContexts {
    fn load(&self, r: &Value) -> Result<Option<Value>> {
        let id = uuid(text(&r["executionId"]))?;
        let worker = uuid(text(&r["workerId"]))?;
        let Some(data) = files::optional(fs::read_to_string(
            self.root.join(format!("contexts/{id}.json")),
        ))?
        else {
            return Ok(None);
        };
        let c = parse(&data)?;
        if c["workspace"]["executionId"] != id
            || c["workspace"]["hostPath"] != json!(self.root.join("clones").join(id))
            || c["hostState"] != json!(self.root.join("provider-state").join(worker))
            || c["hostCredentials"] != json!(self.root.join("credentials").join(worker))
        {
            return Err(err("CONTAINER_CONTEXT_MISMATCH"));
        }
        context(c).map(Some)
    }
    fn stage(&self, record: &Value, r: &Value) -> Result<Value> {
        journal::validate_identity(r)?;
        let worker = uuid(text(&record["id"]))?;
        if worker != r["workerId"] || worker != r["sessionId"] {
            return Err(err("EXECUTION_BINDING_CONFLICT"));
        }
        let provider = text(&record["provider"]);
        let auth = if let Some(a) = self.config["authentication"].get(provider) {
            a.clone()
        } else if let Some(path) = self.config["credentialFiles"][provider].as_str() {
            json!({"kind":"api-key","file":path})
        } else {
            return Err(err("CONTAINER_CREDENTIALS_UNAVAILABLE"));
        };
        let credential = credentials::resolve_container_credential(
            self.runner.as_ref(),
            provider,
            &auth,
            self.config["attemptTimeoutMinutes"].as_i64().unwrap_or(60) * 60000,
            now(),
        )?;
        let existing = self.load(r)?;
        let state = self.root.join("provider-state").join(worker);
        let creds = self.root.join("credentials").join(worker);
        for dir in [&state, &creds] {
            if files::optional(dir.symlink_metadata())?.is_some_and(|m| !m.is_dir()) {
                return Err(err("CONTAINER_TRUST_PATH_REFUSED"));
            }
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(dir)?;
        }
        let id = text(&r["executionId"]);
        let token = self.gateway.issue(GatewayBinding {
            worker_id: worker.into(),
            execution_id: id.into(),
            generation: r["generation"]
                .as_u64()
                .ok_or_else(|| err("INVALID_REQUEST"))?,
        })?;
        atomic(&creds.join("provider.json"), encode(&credential)?)?;
        atomic(&creds.join("reporting-token"), token)?;
        let ws = if let Some(mut c) = existing {
            c["workspace"].take()
        } else {
            let source = Path::new(text(&record["cwd"]));
            let runner = self.runner.as_ref();
            let root = trusted_git(runner, source, &["rev-parse", "--show-toplevel"])?;
            if root.trim() != source.canonicalize()?.to_string_lossy() {
                return Err(err("CONTAINER_CWD_MUST_BE_REPO_ROOT"));
            }
            let ws = &record["workspace"];
            let base = ws["baseRef"].as_str().unwrap_or("HEAD");
            let commit = trusted_git(
                runner,
                source,
                &[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{base}^{{commit}}"),
                ],
            )?;
            let inputs = read_selected_inputs(
                source,
                ws["selectedInputs"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
            )?;
            PrivateCloneProvisioner {
                runner,
                root: &self.root.join("clones"),
            }
            .provision(
                id,
                source,
                commit.trim(),
                ws["branch"].as_str().unwrap_or(&format!("worker/{worker}")),
                &inputs,
            )?
        };
        let url = format!("http://host.docker.internal:{}/v1/report", self.port);
        let ctx = context(
            json!({"workspace":ws,"hostState":state,"hostCredentials":creds,"reportingUrl":url}),
        )?;
        atomic(&creds.join("reporting-url"), url)?;
        Ok(ctx)
    }
}
impl ContainerContexts for BrokerContainerContexts {
    fn prepare<'a>(&'a self, input: &'a ExecutionLaunchInput) -> Task<'a, Value> {
        Box::pin(async move {
            let (this, record, r) = (self.clone(), input.record.clone(), input.identity.clone());
            let ctx = blocking(move || this.stage(&record, &r)).await?;
            let allow = if let Some(grant) = &self.grant {
                grant.allows(text(&ctx["workspace"]["source"])).await?
            } else {
                false
            };
            let provider = text(&input.record["provider"]).to_owned();
            let path = self.root.join(format!(
                "contexts/{}.json",
                text(&input.identity["executionId"])
            ));
            blocking(move || {
                if allow {
                    trust(Path::new(text(&ctx["hostState"])), &provider)?
                }
                atomic(&path, encode(&ctx)?)?;
                Ok(ctx)
            })
            .await
        })
    }
    fn get<'a>(&'a self, r: &'a Value) -> Task<'a, Option<Value>> {
        let (this, r) = (self.clone(), r.clone());
        Box::pin(blocking(move || this.load(&r)))
    }
    fn revoke(&self, id: &str) {
        self.gateway.revoke(id)
    }
    fn release<'a>(&'a self, r: &'a Value) -> Task<'a> {
        Box::pin(async move {
            journal::validate_ref(r)?;
            self.get(r).await?;
            self.revoke(text(&r["executionId"]));
            let path = self.root.join("credentials").join(text(&r["workerId"]));
            blocking(move || {
                files::optional(fs::remove_dir_all(path))?;
                Ok(())
            })
            .await
        })
    }
}
