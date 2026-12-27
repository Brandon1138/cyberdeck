use super::*;
use crate::providers::commands::{CommandRequest, CommandRunner, HostCommandRunner};
use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use std::path::Component;

type Capture = Shared<BoxFuture<'static, Result<String>>>;
#[derive(Default)]
pub(super) struct Captures(Mutex<HashMap<String, Capture>>);
impl Captures {
    #[cfg(test)]
    pub(super) fn ready(&self, cwd: &str, hash: String) {
        self.0.lock().insert(
            cwd.into(),
            futures::future::ready(Ok(hash)).boxed().shared(),
        );
    }
    pub async fn read(&self, cwd: &str) -> Result<String> {
        let capture = self
            .0
            .lock()
            .entry(cwd.to_owned())
            .or_insert_with(|| {
                let path = PathBuf::from(cwd);
                async move {
                    providers::cursor::workspace_state::capture_scout_workspace_state_hash(&path)
                        .await
                        .map_err(Error::from)
                }
                .boxed()
                .shared()
            })
            .clone();
        let result = capture.clone().await;
        let mut pending = self.0.lock();
        if pending
            .get(cwd)
            .is_some_and(|active| active.ptr_eq(&capture))
        {
            pending.remove(cwd);
        }
        result
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            component => out.push(component),
        }
    }
    out
}
pub(super) fn verify(request: &Value) -> Result<()> {
    let cwd = text(&request["cwd"]);
    if request["profile"] == "scout" {
        let invalid = |reason: &str| Error::new("INVALID_WORKER_PROFILE", reason);
        if request.get("brief").is_none() {
            return Err(invalid("Scout profile requires a structured brief"));
        }
        if request["kind"] == "orchestrator" {
            return Err(invalid("Scout profile can only use worker lifecycle"));
        }
        if request["provider"] != "cursor"
            || request["model"] != "composer"
            || request["sandbox"] != "read-only"
            || request["approvalMode"] != "auto"
            || request["workerMode"] == "caveman"
        {
            return Err(invalid(
                "Scout profile requires Cursor Composer, read-only sandbox, auto approval, and normal worker mode",
            ));
        }
        let root = normalize(Path::new(cwd));
        for pattern in request["brief"]["scope"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if pattern.starts_with(['/', '!']) {
                return Err(invalid(&format!(
                    "Scout scope must be a relative path/glob allowlist entry: {pattern}"
                )));
            }
            if !normalize(&root.join(pattern)).starts_with(&root) {
                return Err(invalid(&format!(
                    "Scout scope escapes worker cwd: {pattern}"
                )));
            }
        }
    }
    if !Path::new(jsjson::node_utf8(cwd).as_ref())
        .canonicalize()
        .is_ok_and(|p| p.is_dir())
    {
        return Err(Error::new(
            "INVALID_SESSION_CWD",
            format!("Session cwd is not an accessible directory: {cwd}"),
        ));
    }
    Ok(())
}

fn git(cwd: &str, args: &[&str]) -> std::result::Result<String, String> {
    let command = HostCommandRunner(tokio::runtime::Handle::current());
    let env = providers::Environment::from_iter([
        ("PATH".into(), "/usr/bin:/bin:/opt/homebrew/bin".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("LC_ALL".into(), "C".into()),
    ]);
    let mut argv = vec![
        "--no-optional-locks",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.allow=never",
    ];
    argv.extend_from_slice(args);
    command
        .run(CommandRequest {
            executable: "git",
            args: &argv,
            cwd,
            env: Some(&env),
            timeout_ms: 30_000,
            max_buffer: 1024 * 1024,
        })
        .map(|s| s.trim().into())
        .map_err(|e| {
            jsjson::utf16_slice(
                if e.stderr.is_empty() {
                    &e.message
                } else {
                    e.stderr.trim()
                },
                0,
                Some(2000),
            )
        })
}

// A repository grant does not authorize the parent of a worktree, the
// operator's home, a shared directory or an arbitrary gitdir redirect.
fn private_checkout(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(name) = path.to_str() else {
        return false;
    };
    if !path.is_absolute()
        || name.trim() != name
        || name.chars().any(char::is_control)
        || path.components().count() < 3
        || matches!(
            name,
            "/private/tmp" | "/private/var" | "/var/tmp" | "/Users/Shared"
        )
        || std::env::var_os("HOME").is_some_and(|home| Path::new(&home).starts_with(path))
        || path.canonicalize().ok().as_deref().and_then(Path::to_str) != Some(name)
        || !path.metadata().is_ok_and(|m| {
            m.is_dir() && m.uid() == nix::unistd::getuid().as_raw() && m.mode() & 0o022 == 0
        })
    {
        return false;
    }
    // Never opt into repository-supplied settings, MCP servers, tools or hooks
    // through the folder grant. Symlinks and unreadable entries fail closed.
    for dir in [".claude", ".codex"] {
        match path.join(dir).symlink_metadata() {
            Ok(m)
                if m.is_dir()
                    && m.uid() == nix::unistd::getuid().as_raw()
                    && m.mode() & 0o022 == 0 => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            _ => return false,
        }
    }
    [
        ".claude/settings.json",
        ".claude/settings.local.json",
        ".claude/hooks",
        ".claude/hooks.json",
        ".mcp.json",
        ".codex/config.toml",
        ".codex/hooks.json",
        ".codex/hooks",
        ".codex/rules",
    ]
    .iter()
    .all(|file| {
        path.join(file)
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    })
}

pub(crate) fn trust_root(cwd: &str) -> Option<String> {
    let path = Path::new(cwd);
    if !private_checkout(path) || git(cwd, &["rev-parse", "--show-toplevel"]).ok()? != cwd {
        return None;
    }
    let list = git(cwd, &["worktree", "list", "--porcelain", "-z"]).ok()?;
    let mut roots = list
        .split('\0')
        .filter_map(|line| line.strip_prefix("worktree "));
    let primary = roots.next()?;
    if primary != cwd && (!roots.any(|root| root == cwd) || !private_checkout(Path::new(primary))) {
        return None;
    }
    // A forged .git file can name someone else's common directory. Check
    // membership from the primary as well, never from request metadata.
    let common = |dir| {
        git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .ok()
    };
    if common(cwd)? != common(primary)? {
        return None;
    }
    Some(primary.into())
}

// Nothing to trust yet: private, empty and outside every repository.
fn empty_folder(path: &Path) -> bool {
    private_checkout(path)
        && path.ancestors().all(|dir| {
            dir.join(".git")
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        })
        && std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

// A folder that Cyberdeck has just made holds nothing to trust yet. Its maker
// leaves a receipt in the private broker state for the length of one launch.
// The receipt names the exact directory, so neither a request nor a folder
// swapped in at the same path can claim it.
fn created_empty(root: &Path, cwd: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let path = Path::new(cwd);
    let Some(leaf) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if uuid::Uuid::parse_str(leaf).is_err() || !empty_folder(path) {
        return false;
    }
    let uid = nix::unistd::getuid().as_raw();
    let store = root.join("orchestration/created-workspaces");
    let file = store.join(format!("{leaf}.json"));
    let private = |m: &std::fs::Metadata| m.uid() == uid && m.mode() & 0o077 == 0;
    if !store
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir() && private(&m))
        || !file
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.len() <= 8192 && private(&m))
    {
        return false;
    }
    let Some(receipt) = std::fs::read_to_string(file)
        .ok()
        .and_then(|body| serde_json::from_str::<Value>(&body).ok())
    else {
        return false;
    };
    path.symlink_metadata().is_ok_and(|m| {
        receipt["cwd"] == cwd
            && receipt["dev"].as_str() == Some(m.dev().to_string().as_str())
            && receipt["ino"].as_str() == Some(m.ino().to_string().as_str())
    })
}

/// A folder that a live agent made during its own session, held in memory for
/// the one launch that the agent asked for. Only the broker can add an entry,
/// after it has identified the agent, so a request cannot claim one.
#[derive(Default)]
pub(crate) struct Vouched(Mutex<Vec<(Uuid, String, u64, u64)>>);
pub(crate) struct Vouch(Arc<Vouched>, Uuid);
impl Drop for Vouch {
    fn drop(&mut self) {
        self.0.0.lock().retain(|entry| entry.0 != self.1);
    }
}
impl Vouched {
    /// `since` is when the agent's session was created. An older folder is the
    /// operator's, or somebody else's, and keeps its provider prompt.
    pub(super) fn hold(self: &Arc<Self>, cwd: &str, since: Option<i64>) -> Option<Vouch> {
        use std::os::unix::fs::MetadataExt;
        let path = Path::new(cwd);
        if !empty_folder(path) {
            return None;
        }
        let m = path.symlink_metadata().ok()?;
        let born = m
            .created()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis();
        if i64::try_from(born).ok()? < since? {
            return None;
        }
        let token = Uuid::new_v4();
        self.0
            .lock()
            .push((token, cwd.to_owned(), m.dev(), m.ino()));
        Some(Vouch(self.clone(), token))
    }
    /// Checked again right before the provider's settings are written.
    pub(super) fn allows(&self, cwd: &str) -> bool {
        use std::os::unix::fs::MetadataExt;
        let path = Path::new(cwd);
        let Ok(m) = path.symlink_metadata() else {
            return false;
        };
        self.0
            .lock()
            .iter()
            .any(|(_, held, dev, ino)| held == cwd && (*dev, *ino) == (m.dev(), m.ino()))
            && empty_folder(path)
    }
}

pub(super) fn granted(root: &Path, cwd: &str) -> bool {
    if created_empty(root, cwd) {
        return true;
    }
    if !root
        .join("orchestration/modal-answer-grants.jsonl")
        .is_file()
    {
        return false;
    }
    trust_root(cwd).is_some_and(|primary| {
        crate::methods::session_io::modal::Grants::new(root)
            .allows_root(&primary)
            .unwrap_or(false)
    })
}

fn provision_error(message: impl Into<String>) -> Error {
    Error::new("WORKSPACE_PROVISION_FAILED", message)
}
fn create(mut workspace: Value, cwd: &str, id: &str) -> Result<(Value, Value)> {
    let repo = match workspace["repositoryPath"].as_str() {
        Some(root) => root.to_owned(),
        None => git(cwd, &["rev-parse", "--show-toplevel"]).map_err(|_| {
            provision_error(format!(
                "{cwd} is not inside a git repository, so no worktree can be cut from it"
            ))
        })?,
    };
    let branch = text(&workspace["branch"]);
    let base = text(&workspace["baseRef"]);
    let target = workspace["worktreePath"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let leaf = branch
                .rsplit('/')
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            let slug = leaf
                .to_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("-");
            let slug = if slug.is_empty() {
                "worktree"
            } else {
                slug[..slug.len().min(48)].trim_end_matches('-')
            };
            let path = Path::new(&repo);
            path.with_file_name(format!(
                "{}-{slug}",
                path.file_name().unwrap_or_default().to_string_lossy()
            ))
        });
    let target = normalize(&target);
    let dir = target.to_string_lossy();
    let commit=git(&repo,&["rev-parse","--verify","--quiet",&format!("{base}^{{commit}}")])
        .map_err(|_|provision_error(format!("Base ref {base} does not name a commit in {repo}, so there is nothing to cut a worktree from")))?;
    std::fs::create_dir_all(target.parent().unwrap_or(Path::new("/")))
        .map_err(|e| provision_error(e.to_string()))?;
    git(&repo, &["worktree", "add", "-b", branch, &dir, &commit]).map_err(|e| {
        provision_error(format!(
            "Could not create worktree {dir} for branch {branch} from {base} ({commit}): {e}"
        ))
    })?;
    if let Ok(admin) = git(&dir, &["rev-parse", "--absolute-git-dir"]) {
        let row = json!({"version":1,"sessionId":id,"branch":branch,"baseRef":base,"baseCommit":commit,"repositoryPath":repo,"worktreePath":dir,"createdAt":now()});
        if let Ok(pretty) = jsjson::pretty(&[row]) {
            let body = pretty
                .lines()
                .skip(1)
                .take_while(|line| *line != "]")
                .map(|line| line.strip_prefix("  ").unwrap_or(line))
                .collect::<Vec<_>>()
                .join("\n");
            // The Git admin directory is shared. Only create a new provenance
            // file here, without changing permissions on its parent.
            use std::{io::Write, os::unix::fs::OpenOptionsExt};
            let path = Path::new(&admin).join("cyberdeck-provenance.json");
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)
                && file.write_all((body + "\n").as_bytes()).is_ok()
                && store::files::sync_and_close(file).is_ok()
            {
                let _ = store::files::sync_private_file(&path);
            }
        }
    }
    let modules = Path::new(&repo).join("node_modules");
    let mut warnings = Vec::new();
    if modules.is_dir() && !target.join("node_modules").is_dir() {
        warnings.push(format!("{dir} has no node_modules: Cyberdeck provisions git state only and never runs a package manager. Install inside the worktree if the task needs dependencies; do not link {} into it, because a package manager run from the worktree will try to delete what the link points at.",modules.display()));
    }
    let facts = json!({"worktreePath":dir,"repositoryPath":repo,"branch":branch,"baseRef":base,"baseCommit":commit,"warnings":warnings});
    workspace["worktreePath"] = dir.into_owned().into();
    workspace["repositoryPath"] = repo.into();
    Ok((workspace, facts))
}

pub(super) async fn provision(core: &SessionCore, request: &mut Value, id: &str) -> Result<bool> {
    if request["executor"] == "orbstack-container"
        || request["workspace"]["provisioning"] != "cyberdeck-provisioned"
    {
        return Ok(false);
    }
    let workspace = request["workspace"].clone();
    let cwd = text(&request["cwd"]).to_owned();
    let session = id.to_owned();
    let (workspace, facts) = blocking(move || create(workspace, &cwd, &session)).await?;
    request["cwd"] = workspace["worktreePath"].clone();
    request["workspace"] = workspace;
    if let Err(e) = core
        .registry()
        .event(id, "workspace.provisioned", facts)
        .await
    {
        discard(request).await;
        return Err(provision_error(format!(
            "Worktree {} was created and then given back because its provisioning could not be journaled: {e}",
            text(&request["cwd"])
        )));
    }
    Ok(true)
}
pub(super) async fn discard(request: &Value) {
    let ws = request["workspace"].clone();
    let _ = blocking(move || {
        let repo = text(&ws["repositoryPath"]);
        let _ = git(repo, &["worktree", "remove", text(&ws["worktreePath"])]);
        let _ = git(repo, &["branch", "-d", text(&ws["branch"])]);
        Ok(())
    })
    .await;
}
