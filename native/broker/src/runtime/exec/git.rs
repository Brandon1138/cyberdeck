//! Blocking Git adapters. All invocations pass through the injected runner.
use super::*;
use crate::providers::Environment;
use std::fs;

pub fn trusted_git_environment() -> Environment {
    let overrides = [
        ("core.hooksPath", "/dev/null"),
        ("core.fsmonitor", "false"),
        ("core.sshCommand", "/usr/bin/false"),
        ("credential.helper", ""),
        ("protocol.allow", "never"),
        ("protocol.file.allow", "always"),
        ("submodule.recurse", "false"),
        ("core.attributesFile", "/dev/null"),
        ("diff.external", ""),
    ];
    let mut env: Environment = [
        ("PATH", "/usr/bin:/bin:/opt/homebrew/bin"),
        ("HOME", "/dev/null"),
        ("LC_ALL", "C"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect();
    env.insert("GIT_CONFIG_COUNT".into(), overrides.len().to_string());
    for (i, (key, val)) in overrides.into_iter().enumerate() {
        env.insert(format!("GIT_CONFIG_KEY_{i}"), key.into());
        env.insert(format!("GIT_CONFIG_VALUE_{i}"), val.into());
    }
    env
}
pub fn trusted_git(runner: &dyn CommandRunner, cwd: &Path, args: &[&str]) -> Result<String> {
    let cwd = cwd.to_string_lossy();
    let mut argv = vec!["--no-optional-locks", "-C", &cwd];
    argv.extend_from_slice(args);
    runner
        .run(CommandRequest {
            executable: "/usr/bin/git",
            args: &argv,
            cwd: ".",
            env: Some(&trusted_git_environment()),
            timeout_ms: 30_000,
            max_buffer: 64 * 1024 * 1024,
        })
        .map_err(|e| RegistryError::new("GIT_FAILED", e.message))
}
fn git(
    runner: &dyn CommandRunner,
    cwd: &str,
    args: &[&str],
    timeout_ms: u64,
) -> Result<Option<String>> {
    let mut argv = vec!["-C", cwd];
    argv.extend_from_slice(args);
    let output = runner
        .run(CommandRequest {
            executable: "git",
            args: &argv,
            cwd: ".",
            env: None,
            timeout_ms,
            max_buffer: 1024 * 1024,
        })
        .map_err(|e| {
            RegistryError::new(
                "GIT_FAILED",
                jsjson::utf16_slice(e.stderr.trim(), 0, Some(2000)),
            )
        })?;
    Ok((!output.trim().is_empty()).then(|| output.trim().into()))
}
pub(super) fn resolve(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in std::env::current_dir()
        .unwrap_or_default()
        .join(path)
        .components()
    {
        match component {
            std::path::Component::ParentDir => {
                result.pop();
            }
            std::path::Component::CurDir => {}
            c => result.push(c),
        }
    }
    result
}
fn valid_ref(v: &str) -> bool {
    !v.is_empty()
        && !v.starts_with('-')
        && !v.contains("..")
        && jsjson::utf16_len(v) <= 255
        && !v
            .chars()
            .any(|c| c.is_whitespace() || "~^:?*[\\\0".contains(c))
}
pub struct GitWorkspaceProbe(pub Arc<dyn CommandRunner>);
impl GitWorkspaceProbe {
    fn ask(&self, cwd: &str, args: &[&str]) -> Option<String> {
        git(self.0.as_ref(), cwd, args, 5000).ok().flatten()
    }
    pub fn git_common_directory(&self, cwd: &str) -> Option<PathBuf> {
        self.ask(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map(|s| resolve(Path::new(&s)))
    }
    pub fn worktree_root(&self, cwd: &str) -> Option<PathBuf> {
        self.ask(cwd, &["rev-parse", "--show-toplevel"])
            .map(|s| resolve(Path::new(&s)))
    }
    pub fn checked_out_branch(&self, cwd: &str) -> Option<String> {
        self.ask(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])
    }
    pub fn ref_resolves(&self, cwd: &str, name: &str) -> bool {
        valid_ref(name)
            && self
                .ask(
                    cwd,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{name}^{{commit}}"),
                    ],
                )
                .is_some()
    }
    pub fn is_bare_repository(&self, dir: &str) -> Option<bool> {
        self.ask(dir, &["rev-parse", "--is-bare-repository"])?
            .parse()
            .ok()
    }
    pub fn primary_worktree(&self, dir: &str) -> Option<PathBuf> {
        let dir_path = Path::new(dir);
        if let Some(config) = self.ask(dir, &["config", "--get", "core.worktree"]) {
            return Some(resolve(&dir_path.join(config)));
        }
        let list = self.ask(dir, &["worktree", "list", "--porcelain"])?;
        let reported = resolve(Path::new(list.lines().next()?.strip_prefix("worktree ")?));
        (reported != resolve(dir_path)).then_some(reported)
    }
}
pub fn default_worktree_path(repository: &str, branch: &str) -> PathBuf {
    let path = resolve(Path::new(repository));
    let leaf = branch
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or(branch)
        .to_lowercase();
    let slug = leaf
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() {
        "worktree"
    } else {
        slug[..slug.len().min(48)].trim_end_matches('-')
    };
    path.with_file_name(format!(
        "{}-{slug}",
        path.file_name().unwrap_or_default().to_string_lossy()
    ))
}
pub struct GitWorktreeProvisioner(pub Arc<dyn CommandRunner>);
impl GitWorktreeProvisioner {
    pub fn provision(&self, request: &Value) -> Result<Value> {
        let mut ws = request["workspace"].clone();
        let cwd = text(&request["cwd"]);
        let repo = match ws["repositoryPath"].as_str() {
            Some(p) => p.to_owned(),
            None => {
                let root=git(self.0.as_ref(),cwd,&["rev-parse","--show-toplevel"],30000).ok().flatten()
                    .ok_or_else(||RegistryError::new("WORKTREE_REPOSITORY_UNRESOLVED",format!("{cwd} is not inside a git repository, so no worktree can be cut from it")))?;
                resolve(Path::new(&root)).to_string_lossy().into_owned()
            }
        };
        let branch = text(&ws["branch"]).to_owned();
        let base = text(&ws["baseRef"]).to_owned();
        if !valid_ref(&base) || !valid_ref(&branch) || !Path::new(&repo).is_absolute() {
            return Err(err("INVALID_REQUEST"));
        }
        let path = ws["worktreePath"]
            .as_str()
            .map(|s| resolve(Path::new(s)))
            .unwrap_or_else(|| default_worktree_path(&repo, &branch));
        let target = path.to_string_lossy();
        ws["worktreePath"] = json!(target);
        ws["repositoryPath"] = json!(repo);
        let commit=git(self.0.as_ref(),&repo,&["rev-parse","--verify","--quiet",&format!("{base}^{{commit}}")],30000).ok().flatten()
            .ok_or_else(||RegistryError::new("WORKTREE_BASE_REF_UNRESOLVED",format!("Base ref {base} does not name a commit in {repo}, so there is nothing to cut a worktree from")))?;
        fs::create_dir_all(path.parent().ok_or_else(|| err("INVALID_REQUEST"))?)?;
        git(self.0.as_ref(),&repo,&["worktree","add","-b",&branch,&target,&commit],30000)
            .map_err(|e|RegistryError::new("WORKTREE_CREATE_FAILED",format!("Could not create worktree {target} for branch {branch} from {base} ({commit}): {e}")))?;
        if let Ok(Some(admin)) = git(
            self.0.as_ref(),
            &target,
            &["rev-parse", "--absolute-git-dir"],
            30000,
        ) {
            let provenance = json!({"version":1,"sessionId":request["sessionId"],"branch":branch,"baseRef":base,"baseCommit":commit,"repositoryPath":repo,"worktreePath":target,"createdAt":iso(now())});
            let mut body = String::from("{\n");
            let mut lines = vec![];
            for (key, value) in provenance.as_object().expect("provenance") {
                lines.push(format!("  \"{key}\": {}", encode(value)?));
            }
            body.push_str(&lines.join(",\n"));
            body.push_str("\n}\n");
            let _ = fs::write(Path::new(&admin).join("cyberdeck-provenance.json"), body);
        }
        let modules = Path::new(&repo).join("node_modules");
        let mut warnings = vec![];
        if modules.is_dir() && !path.join("node_modules").is_dir() {
            warnings.push(format!("{target} has no node_modules: Cyberdeck provisions git state only and never runs a package manager. Install inside the worktree if the task needs dependencies; do not link {} into it, because a package manager run from the worktree will try to delete what the link points at.",modules.display()));
        }
        Ok(json!({"workspace":ws,"baseCommit":commit,"warnings":warnings}))
    }
    pub fn discard(&self, ws: &Value) {
        if let (Some(repo), Some(path), Some(branch)) = (
            ws["repositoryPath"].as_str(),
            ws["worktreePath"].as_str(),
            ws["branch"].as_str(),
        ) && Path::new(path).is_absolute()
            && valid_ref(branch)
        {
            let _ = git(self.0.as_ref(), repo, &["worktree", "remove", path], 30000);
            let _ = git(self.0.as_ref(), repo, &["branch", "-d", branch], 30000);
        }
    }
}
