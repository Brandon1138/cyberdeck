//! The repository behind a thread's cwd, for the one-time Fleet project seed.
//! Mirrors `FleetProjectService.resolve` and `gitOutputIn` + `trustedGitEnvironment`.
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);
const OVERRIDES: [(&str, &str); 9] = [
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

/// The Fleet root for `cwd`: the repository for a linked worktree, otherwise
/// the top-level. `None` when git has no repository there or cannot run.
pub(super) fn project_root(cwd: &str) -> Option<String> {
    let absolute = normalize(&std::env::current_dir().ok()?.join(cwd));
    let toplevel = git(&absolute, "--show-toplevel").unwrap_or_default();
    if toplevel.is_empty() {
        return None;
    }
    let resolved = |value: Option<String>| match value {
        Some(v) if !v.is_empty() => Some(normalize(&absolute.join(v))),
        _ => None,
    };
    let git_dir = resolved(git(&absolute, "--git-dir"));
    let common_dir = resolved(git(&absolute, "--git-common-dir"));
    if let (Some(git_dir), Some(common)) = (git_dir, common_dir)
        && git_dir != common
        && common.file_name().is_some_and(|name| name == ".git")
        && let Some(root) = common.parent()
    {
        return Some(root.to_string_lossy().into_owned());
    }
    Some(toplevel)
}

fn git(cwd: &Path, flag: &str) -> Option<String> {
    let mut command = Command::new("git");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/opt/homebrew/bin")
        .env("HOME", "/dev/null")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", OVERRIDES.len().to_string());
    for (index, (key, value)) in OVERRIDES.iter().enumerate() {
        command
            .env(format!("GIT_CONFIG_KEY_{index}"), key)
            .env(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
    let mut child = command
        .args(["--no-optional-locks", "-c", "core.quotePath=false", "-C"])
        .arg(cwd)
        .args(["rev-parse", flag])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    Some(out.trim().to_owned())
}

/// Lexical `path.resolve`: drop `.`, fold `..`, keep symlinks as written.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn resolves_repository_worktree_and_non_repository() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let repo_str = repo.to_string_lossy().into_owned();
        assert_eq!(project_root(&repo_str), Some(repo_str.clone()));
        assert_eq!(
            project_root(&repo.join("sub").to_string_lossy()),
            Some(repo_str.clone())
        );
        let linked = base.join("linked");
        run(&repo, &["worktree", "add", "-q", linked.to_str().unwrap()]);
        assert_eq!(project_root(&linked.to_string_lossy()), Some(repo_str));
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(project_root(&plain.to_string_lossy()), None);
        assert_eq!(project_root(&base.join("missing").to_string_lossy()), None);
    }
}
