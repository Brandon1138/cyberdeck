use super::live::*;
use crate::providers::{
    Environment,
    commands::{CommandRequest, CommandRunner, HostCommandRunner},
};
use std::path::{Component, Path, PathBuf};

pub(super) fn git(cwd: &str, words: &[&str]) -> Option<String> {
    let env = Environment::from_iter([
        ("PATH".into(), "/usr/bin:/bin:/opt/homebrew/bin".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("LC_ALL".into(), "C".into()),
    ]);
    let mut args = vec![
        "--no-optional-locks",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.allow=never",
    ];
    args.extend_from_slice(words);
    HostCommandRunner(tokio::runtime::Handle::current())
        .run(CommandRequest {
            executable: "git",
            args: &args,
            cwd,
            env: Some(&env),
            timeout_ms: 10000,
            max_buffer: 1024 * 1024,
        })
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}
pub(super) fn primary(cwd: &str) -> Option<PathBuf> {
    let dir = Path::new(cwd).join(git(cwd, &["rev-parse", "--git-common-dir"])?);
    if dir.ends_with(".git") {
        return dir.parent().map(PathBuf::from);
    }
    if git(cwd, &["rev-parse", "--is-bare-repository"])? == "true" {
        return None;
    }
    git(cwd, &["worktree", "list", "--porcelain"])?
        .lines()
        .next()?
        .strip_prefix("worktree ")
        .map(PathBuf::from)
}
fn normalize(s: &str) -> PathBuf {
    let mut p = PathBuf::new();
    for component in Path::new(s).components() {
        match component {
            Component::CurDir => (),
            Component::ParentDir => {
                p.pop();
            }
            v => p.push(v),
        }
    }
    p
}
fn default_path(repo: &str, branch: &str) -> String {
    let leaf = branch
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let mut slug = leaf
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        slug = "worktree".into()
    }
    slug.truncate(48);
    format!("{repo}-{}", slug.trim_end_matches('-'))
}
pub(super) fn validate(p: &mut Value) -> Result<(), RpcError> {
    let cwd = text(&p["cwd"]);
    let w = &p["workspace"];
    let missing = "WORKSPACE_WORKTREE_MISSING";
    let outside = "WORKSPACE_CWD_OUTSIDE_WORKTREE";
    let kind = text(&w["provisioning"]);
    let branch = text(&w["branch"]);
    let base = text(&w["baseRef"]);
    let worker = kind == "worker-provisioned";
    let pre = kind == "pre-provisioned";
    let fail = |code: &str, msg: String| Err(RpcError::new(code, msg));
    let root = |dir: &str| git(dir, &["rev-parse", "--show-toplevel"]);
    let repo = if pre || worker {
        None
    } else {
        Some(root(cwd).ok_or_else(||RpcError::new(missing,format!("Worker cwd {cwd} is not inside a git repository, so no worktree can be cut from it")))?)
    };
    let target = w["worktreePath"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| default_path(repo.as_deref().unwrap_or_default(), branch));
    let contains = normalize(cwd).starts_with(normalize(&target));
    if pre && !contains {
        return fail(
            outside,
            format!("Worker cwd {cwd} is outside its declared worktree {target}"),
        );
    }
    if !pre && contains {
        let why = if worker {
            "it is supposed to create"
        } else {
            "Cyberdeck is being asked to create"
        };
        return fail(
            outside,
            format!(
                "Worker cwd {cwd} is inside the worktree {target} {why}. Start the worker in the repository the worktree is cut from."
            ),
        );
    }
    let roots = array(&w["writableRoots"])
        .iter()
        .map(|v| normalize(text(v)))
        .collect::<std::collections::BTreeSet<_>>();
    let covered = |path: &str| {
        let path = normalize(path);
        path.starts_with(normalize(cwd)) || roots.iter().any(|r| path.starts_with(r))
    };
    if worker {
        if p["sandbox"] != "workspace-write" {
            return fail(
                "WORKSPACE_PROVISIONING_REQUIRES_WRITE",
                format!(
                    "Workspace {target} is worker-provisioned, so the worker must run `git worktree add`, which a read-only sandbox denies. Request sandbox workspace-write, or pre-provision the worktree and declare provisioning pre-provisioned."
                ),
            );
        }
        if !covered(&target) {
            return fail(
                "WORKSPACE_TARGET_NOT_WRITABLE",
                format!(
                    "A worker-provisioned workspace must be able to create {target}, which is outside the worker's cwd {cwd}. Add {target} or its parent to writableRoots."
                ),
            );
        }
        let common=git(cwd,&["rev-parse","--path-format=absolute","--git-common-dir"]).ok_or_else(||RpcError::new(missing,format!("Worker cwd {cwd} is not inside a git repository, so no worktree can be created from it")))?;
        if !covered(&common) {
            return fail(
                "WORKSPACE_GIT_DIR_NOT_WRITABLE",
                format!(
                    "A worker-provisioned workspace must be able to write {common}, where `git worktree add` creates refs/heads/{branch} and the worktree administrative directory. Add {common} to writableRoots."
                ),
            );
        }
    } else if pre {
        let found = root(&target).ok_or_else(|| {
            RpcError::new(
                missing,
                format!(
                    "Declared worktree {target} is not a git worktree; nothing pre-provisioned it"
                ),
            )
        })?;
        if normalize(&found) != normalize(&target) {
            return fail(
                missing,
                format!("Declared worktree {target} is inside worktree {found}, not its root"),
            );
        }
        let current = git(&target, &["symbolic-ref", "--short", "HEAD"]);
        if current.as_deref() != Some(branch) {
            let found = current
                .map(|v| format!("; found {v}"))
                .unwrap_or_else(|| " (detached HEAD)".into());
            return fail(
                "WORKSPACE_BRANCH_MISMATCH",
                format!("Declared branch {branch} is not checked out at {target}{found}"),
            );
        }
    }
    let resolves = |r: &str| {
        git(
            if pre { &target } else { cwd },
            &["rev-parse", "--verify", "--quiet", "--end-of-options", r],
        )
        .is_some()
    };
    if !resolves(base) {
        let at = if pre {
            target.clone()
        } else {
            format!("the repository at {cwd}")
        };
        return fail(
            "WORKSPACE_BASE_REF_UNRESOLVED",
            format!("Base ref {base} does not resolve in {at}"),
        );
    }
    if let Some(repo) = &repo {
        if resolves(&format!("refs/heads/{branch}")) {
            return fail(
                "WORKSPACE_BRANCH_EXISTS",
                format!(
                    "Branch {branch} already exists in {repo}. Pick a branch nothing has claimed, or pre-provision the worktree yourself and declare provisioning pre-provisioned."
                ),
            );
        }
        if root(&target).is_some() {
            return fail(
                "WORKSPACE_TARGET_EXISTS",
                format!(
                    "{target} is already a git worktree. Cyberdeck will not reuse or overwrite it; declare a different branch, or name a free worktreePath explicitly."
                ),
            );
        }
    }
    let extras = roots
        .iter()
        .filter(|v| worker || **v != normalize(&target))
        .map(|v| v.to_string_lossy())
        .collect::<Vec<_>>();
    if p["sandbox"] == "read-only" && !extras.is_empty() {
        return fail(
            "WRITABLE_ROOTS_REQUIRE_WORKSPACE_WRITE",
            format!(
                "Writable roots were requested for a read-only {} session: {}. A read-only sandbox cannot grant them; ask for sandbox workspace-write, or drop the roots.",
                text(&p["provider"]),
                extras.join(", ")
            ),
        );
    }
    if let Some(repo) = repo {
        p["workspace"]["repositoryPath"] = repo.into();
        p["workspace"]["worktreePath"] = target.into();
    } else if pre
        && w.get("repositoryPath").is_none()
        && let Some(dir) = primary(&target)
    {
        p["workspace"]["repositoryPath"] = dir.to_string_lossy().as_ref().into()
    }
    Ok(())
}
