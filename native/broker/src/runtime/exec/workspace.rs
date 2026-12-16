//! Private snapshots never use a linked worktree or implicit dirty-input copy.
//! All entry points here are blocking, including the injected Git runner.
use super::*;
use git::trusted_git;
use indexmap::IndexSet;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, Metadata, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
};

const LIMIT: u64 = 512 * 1024 * 1024;
pub fn content_hash(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}
pub fn safe_relative_path(s: &str) -> Result<()> {
    if s.contains(['\\', '\0'])
        || s.split('/')
            .any(|p| matches!(p, "" | "." | "..") || p.eq_ignore_ascii_case(".git"))
    {
        return Err(err("WORKSPACE_PATH_REFUSED"));
    }
    Ok(())
}
fn stat(path: &Path) -> Result<Option<Metadata>> {
    Ok(files::optional(fs::symlink_metadata(path))?)
}
fn executable(m: &Metadata) -> bool {
    m.permissions().mode() & 0o111 != 0
}
fn capture(path: &Path, limit: u64, mut copy: Option<&mut Vec<u8>>) -> Result<(String, u64, bool)> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let before = file.metadata()?;
    if !before.is_file() || before.len() > limit {
        return Err(err("WORKSPACE_CAPTURE_LIMIT"));
    }
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > limit {
            return Err(err("WORKSPACE_CAPTURE_LIMIT"));
        }
        hash.update(&buf[..n]);
        if let Some(out) = copy.as_mut() {
            out.extend_from_slice(&buf[..n])
        }
    }
    let after = file.metadata()?;
    if before.modified()? != after.modified()? || before.len() != after.len() || size != after.len()
    {
        return Err(err("WORKSPACE_CHANGED_DURING_CAPTURE"));
    }
    Ok((hex::encode(hash.finalize()), size, executable(&before)))
}
pub fn workspace_manifest(root: &Path, limit: u64, external_links: bool) -> Result<Vec<Value>> {
    if !root.symlink_metadata()?.is_dir() {
        return Err(err("WORKSPACE_PATH_REFUSED"));
    }
    let mut stack = vec![root.to_path_buf()];
    let mut facts = Vec::new();
    let mut total = 0;
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_name() == ".git" {
                continue;
            }
            let abs = entry.path();
            let rel = abs
                .strip_prefix(root)
                .map_err(|_| err("WORKSPACE_PATH_REFUSED"))?
                .to_str()
                .ok_or_else(|| err("WORKSPACE_PATH_REFUSED"))?;
            safe_relative_path(rel)?;
            let meta = abs.symlink_metadata()?;
            if meta.is_dir() {
                stack.push(abs);
                continue;
            }
            let (kind, hash, n) = if meta.is_symlink() {
                let target = fs::read_link(&abs)?;
                if !external_links
                    && !git::resolve(&dir.join(&target)).starts_with(git::resolve(root))
                {
                    return Err(err("WORKSPACE_SYMLINK_ESCAPE"));
                }
                let body = target.to_string_lossy();
                ("symlink", content_hash(body.as_bytes()), body.len() as u64)
            } else if meta.is_file() {
                let (hash, n, _) = capture(&abs, limit - total, None)?;
                ("file", hash, n)
            } else {
                return Err(err("WORKSPACE_SPECIAL_FILE_REFUSED"));
            };
            total += n;
            if total > limit {
                return Err(err("WORKSPACE_CAPTURE_LIMIT"));
            }
            facts.push(json!({"path":rel,"kind":kind,"sha256":hash,"bytes":n,"executable":executable(&meta)}));
        }
    }
    facts.sort_by(|a, b| jsjson::locale_compare(text(&a["path"]), text(&b["path"])));
    Ok(facts)
}
pub struct SelectedInput {
    selection: Value,
    bytes: Option<Vec<u8>>,
}
fn parents(source: &Path, path: &str, create: bool) -> Result<()> {
    safe_relative_path(path)?;
    let mut cursor = source.to_owned();
    for part in path.split('/').take(path.matches('/').count()) {
        cursor.push(part);
        match stat(&cursor)? {
            Some(m) if !m.is_dir() => {
                return Err(err(if create {
                    "WORKSPACE_PATH_REFUSED"
                } else {
                    "WORKSPACE_SYMLINK_ESCAPE"
                }));
            }
            None if create => fs::create_dir(&cursor)?,
            _ => {}
        }
    }
    Ok(())
}
pub fn read_selected_inputs(source: &Path, selections: &[Value]) -> Result<Vec<SelectedInput>> {
    let mut total = 0;
    let mut inputs = vec![];
    for s in selections {
        let path = text(&s["path"]);
        parents(source, path, false)?;
        let abs = source.join(path);
        let bytes = if s["action"] == "delete" {
            if stat(&abs)?.is_some() {
                return Err(err("WORKSPACE_INPUT_CHANGED"));
            }
            None
        } else {
            let mut data = vec![];
            let (hash, n, x) =
                capture(&abs, (LIMIT - total).min(64 * 1024 * 1024), Some(&mut data))?;
            total += n;
            if s["action"] != "write" || s["sha256"] != hash || s["executable"] != x {
                return Err(err("WORKSPACE_INPUT_CHANGED"));
            }
            Some(data)
        };
        inputs.push(SelectedInput {
            selection: s.clone(),
            bytes,
        });
    }
    Ok(inputs)
}
pub fn verify_selected_input(
    runner: &dyn CommandRunner,
    source: &Path,
    clone: &Path,
    inputs: &[SelectedInput],
) -> Result<()> {
    let facts = workspace_manifest(clone, LIMIT, false)?;
    let baseline: IndexMap<_, _> = facts.iter().map(|f| (text(&f["path"]), f)).collect();
    let listed = trusted_git(
        runner,
        source,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    let selected: IndexMap<_, _> = inputs
        .iter()
        .map(|f| (text(&f.selection["path"]), &f.selection))
        .collect();
    if selected.len() != inputs.len() {
        return Err(err("WORKSPACE_INPUT_DUPLICATE"));
    }
    let mut known: IndexSet<_> = listed.split('\0').filter(|p| !p.is_empty()).collect();
    known.extend(baseline.keys().copied());
    if selected.keys().any(|p| !known.contains(*p)) {
        return Err(err("WORKSPACE_INPUT_IGNORED_OR_UNKNOWN"));
    }
    let mut total = 0;
    for path in known {
        parents(source, path, false)?;
        let abs = source.join(path);
        let previous = baseline.get(path);
        let file = selected.get(path);
        let Some(m) = stat(&abs)? else {
            if previous.is_some() && file.is_none_or(|f| f["action"] != "delete") {
                return Err(err("WORKSPACE_DIRTY_INPUT_REQUIRED"));
            }
            continue;
        };
        if m.is_symlink() {
            let hash = content_hash(fs::read_link(&abs)?.to_string_lossy().as_bytes());
            if file.is_none()
                && previous.is_some_and(|p| p["kind"] == "symlink" && p["sha256"] == hash)
            {
                continue;
            }
            return Err(err("WORKSPACE_SYMLINK_INPUT_UNSUPPORTED"));
        }
        if !m.is_file() {
            return Err(err("WORKSPACE_SPECIAL_FILE_REFUSED"));
        }
        let (hash, n, x) = capture(&abs, LIMIT - total, None)?;
        total += n;
        if previous.is_none_or(|p| p["sha256"] != hash || p["executable"] != x) && file.is_none() {
            return Err(err("WORKSPACE_DIRTY_INPUT_REQUIRED"));
        }
        if file
            .is_some_and(|f| f["action"] == "delete" || f["sha256"] != hash || f["executable"] != x)
        {
            return Err(err("WORKSPACE_INPUT_CHANGED"));
        }
    }
    Ok(())
}
pub struct PrivateCloneProvisioner<'a> {
    pub runner: &'a dyn CommandRunner,
    pub root: &'a Path,
}
impl PrivateCloneProvisioner<'_> {
    pub fn provision(
        &self,
        id: &str,
        source: &Path,
        base: &str,
        branch: &str,
        inputs: &[SelectedInput],
    ) -> Result<Value> {
        uuid(id)?;
        if !source.is_absolute() || !hex_id(base, 40) {
            return Err(err("WORKSPACE_BASE_INVALID"));
        }
        if branch.len() > 201
            || !branch.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !branch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/_-".contains(&b))
        {
            return Err(err("WORKSPACE_BRANCH_INVALID"));
        }
        if trusted_git(
            self.runner,
            source,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{base}^{{commit}}"),
            ],
        )?
        .trim()
            != base
        {
            return Err(err("WORKSPACE_BASE_MISMATCH"));
        }
        let target = self.root.join(id);
        let staging = self.root.join(format!("{id}.preparing"));
        mkdir(self.root)?;
        fs::DirBuilder::new().mode(0o700).create(&staging)?;
        let mut changed = false;
        let result = (|| {
            trusted_git(
                self.runner,
                self.root,
                &[
                    "clone",
                    "--no-local",
                    "--no-checkout",
                    "--",
                    &source.to_string_lossy(),
                    &staging.to_string_lossy(),
                ],
            )?;
            trusted_git(
                self.runner,
                &staging,
                &["checkout", "--no-recurse-submodules", "-b", branch, base],
            )?;
            if !staging.join(".git").symlink_metadata()?.is_dir() {
                return Err(err("WORKSPACE_GIT_NOT_PRIVATE"));
            }
            verify_selected_input(self.runner, source, &staging, inputs)?;
            for input in inputs {
                let s = &input.selection;
                let path = text(&s["path"]);
                parents(&staging, path, true)?;
                let dest = staging.join(path);
                if stat(&dest)?.is_some_and(|m| m.is_symlink()) {
                    return Err(err("WORKSPACE_PATH_REFUSED"));
                }
                changed = true;
                if let Some(bytes) = &input.bytes {
                    if content_hash(bytes) != s["sha256"] {
                        return Err(err("WORKSPACE_INPUT_MISMATCH"));
                    }
                    let mode = if s["executable"] == true {
                        0o700
                    } else {
                        0o600
                    };
                    let mut file = OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .mode(mode)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(dest)?;
                    file.write_all(bytes)?;
                    file.set_permissions(fs::Permissions::from_mode(mode))?;
                } else {
                    files::optional(fs::remove_file(dest))?;
                }
            }
            let facts = Value::Array(workspace_manifest(&staging, LIMIT, false)?);
            let workspace = json!({"mode":"independent-clone","executionId":id,"hostPath":target,"guestPath":"/workspace","source":source,"baseCommit":base,"branch":branch,"manifestHash":content_hash(encode(&facts)?)});
            if stat(&target)?.is_some() {
                return Err(err("WORKSPACE_TARGET_EXISTS"));
            }
            fs::rename(&staging, &target)?;
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(self.root.join(format!("{id}.manifest.json")))?;
            file.write_all(encode(&json!({"workspace":workspace,"files":facts}))?.as_bytes())?;
            Ok(workspace)
        })();
        if result.is_err() && !changed {
            let _ = fs::remove_dir_all(staging);
        }
        result
    }
}
