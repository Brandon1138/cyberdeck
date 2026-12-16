use super::super::{ProviderError, Result, blocking, resolve};
use super::mcp_isolation::bounded_command;
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use tokio::process::Command;

const MAX_GIT_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
async fn git(root: &Path, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .arg("--no-optional-locks")
        .args(args);
    bounded_command(command, MAX_GIT_OUTPUT_BYTES).await
}
pub async fn canonical_scout_repository_root(path: &Path) -> Result<PathBuf> {
    let canonical = tokio::fs::canonicalize(path).await?;
    let output = git(&canonical, &["rev-parse", "--show-toplevel"]).await?;
    let root = tokio::fs::canonicalize(output.trim()).await?;
    if root != canonical {
        return Err(ProviderError::new(format!(
            "Scout egress root must be the exact Git repository root: {}",
            root.display()
        )));
    }
    Ok(root)
}
pub async fn capture_scout_workspace_state_hash(cwd: &Path) -> Result<String> {
    let root = canonical_scout_repository_root(cwd).await?;
    let (head, status, untracked) = tokio::join!(
        git(&root, &["rev-parse", "--verify", "HEAD"]),
        git(
            &root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"]
        ),
        git(&root, &["ls-files", "--others", "--exclude-standard", "-z"])
    );
    let (status, untracked) = (status?, untracked?);
    let diff = if head.is_ok() {
        git(&root, &["diff", "--no-ext-diff", "--binary", "HEAD", "--"]).await?
    } else {
        let (index, worktree) = tokio::try_join!(
            git(
                &root,
                &["diff", "--no-ext-diff", "--binary", "--cached", "--"]
            ),
            git(&root, &["diff", "--no-ext-diff", "--binary", "--"])
        )?;
        format!("{index}\0{worktree}")
    };
    blocking(move || {
        fingerprint(
            &root,
            &head.unwrap_or_else(|_| "UNBORN\n".into()),
            &status,
            &diff,
            &untracked,
        )
    })
    .await
}
pub(super) fn fingerprint(
    root: &Path,
    head: &str,
    status: &str,
    diff: &str,
    untracked: &str,
) -> Result<String> {
    let mut hash = Sha256::new();
    for piece in [
        "HEAD\0",
        head,
        "\0STATUS\0",
        status,
        "\0TRACKED_DIFF\0",
        diff,
        "\0UNTRACKED\0",
    ] {
        hash.update(piece);
    }
    let mut paths = untracked
        .split('\0')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    paths.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    for path in paths {
        let file = resolve(&root.join(path))?;
        if !file.starts_with(root) {
            return Err(ProviderError::new(format!(
                "Git returned an untracked path outside Scout root: {path}"
            )));
        }
        let metadata = fs::symlink_metadata(&file)?;
        hash.update(format!("{path}\0{}\0", metadata.mode()));
        if metadata.is_symlink() {
            hash.update(b"symlink\0");
            hash.update(fs::read_link(file)?.to_string_lossy().as_bytes());
        } else if metadata.is_file() {
            hash.update(b"file\0");
            std::io::copy(&mut fs::File::open(file)?, &mut hash)?;
        } else {
            hash.update(format!("special:{}", metadata.size()));
        }
        hash.update(b"\0");
    }
    Ok(hex::encode(hash.finalize()))
}
