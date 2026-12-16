use super::{
    Result, StoreError, check, open_contained_source,
    source::{open_beneath, scan, stamp},
    strict, text, uuid,
};
use crate::{
    jsjson,
    store::{files, lines::Version},
};
use nix::errno::Errno;
use serde_json::{Value, json};
use std::{
    ffi::{CStr, OsStr},
    fs::{self, File},
    io::{self, Read},
    os::{fd::IntoRawFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
};

const CONFLICT: &str = "NATIVE_BINDING_CONFLICT";
const INVALID: &str = "NATIVE_SOURCE_ERROR";
const MISSING: &str = "NATIVE_SOURCE_MISSING";
const LIMIT: &str = "NATIVE_DISCOVERY_LIMIT";

#[derive(PartialEq, Eq, Debug, Clone)]
pub struct ResolvedSource {
    pub root: PathBuf,
    pub path: PathBuf,
    pub native_session_id: String,
    pub session_id: String,
    pub provider: String,
    pub execution_id: String,
    pub generation: u64,
}

fn positive_absence(e: StoreError) -> StoreError {
    if matches!(&e, StoreError::Io(err) if err.kind()==io::ErrorKind::NotFound) {
        StoreError::Invalid(MISSING)
    } else {
        e
    }
}
fn claude_path(id: &str) -> String {
    format!(".claude/projects/-workspace/{id}.jsonl")
}
fn valid_id(id: &str) -> Result<()> {
    check(crate::store::jobs::schema::uuid(id), INVALID)
}
pub(super) fn state_root(root: &Path, id: &str) -> Result<PathBuf> {
    valid_id(id)?;
    Ok(root.join("provider-state").join(id))
}
pub(super) fn binding_path(root: &Path, id: &str) -> Result<PathBuf> {
    valid_id(id)?;
    Ok(root.join("native-bindings").join(format!("{id}.json")))
}

fn read_binding(path: &Path) -> Result<Option<Value>> {
    let Some(file) = files::optional(File::open(path))? else {
        return Ok(None);
    };
    let mut body = String::new();
    file.take(65537).read_to_string(&mut body)?;
    check(body.len() <= 65536, INVALID)?;
    let v = jsjson::document(&body)?;
    check(
        strict(
            &v,
            &[
                "sessionId",
                "nativeSessionId",
                "relativePath",
                "provider",
                "executionId",
            ],
        ) && uuid(&v["sessionId"])
            && uuid(&v["nativeSessionId"])
            && v.get("executionId").is_none_or(uuid)
            && matches!(text(&v["provider"]), "claude" | "codex")
            && !text(&v["relativePath"]).is_empty(),
        INVALID,
    )?;
    Ok(Some(v.0.clone()))
}

fn claude_id(root: &Path, bound: &Value, session_id: &str) -> Result<String> {
    let id = bound["nativeSessionId"].as_str().unwrap_or(session_id);
    check(
        bound.is_null() || bound["relativePath"] == claude_path(id),
        CONFLICT,
    )?;
    let file = match open_contained_source(root, &root.join("cyberdeck-native-binding.json")) {
        Err(StoreError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(id.into()),
        other => other?,
    };
    let meta = file.metadata()?;
    check(
        meta.is_file() && meta.len() <= 65536,
        "NATIVE_BINDING_LIMIT",
    )?;
    let mut body = String::new();
    file.take(65537).read_to_string(&mut body)?;
    check(body.len() <= 65536, "NATIVE_BINDING_LIMIT")?;
    let hook = jsjson::document(&body)?;
    check(
        strict(&hook, &["nativeSessionId", "relativePath"])
            && uuid(&hook["nativeSessionId"])
            && hook["relativePath"].is_string(),
        INVALID,
    )?;
    let id = text(&hook["nativeSessionId"]);
    check(hook["relativePath"] == claude_path(id), CONFLICT)?;
    Ok(id.into())
}

pub(super) fn codex_id(file: &File, version: Version) -> Result<Option<String>> {
    let mut found = None;
    scan(file, 0, version.size, |_, raw| {
        let f = jsjson::document(&String::from_utf8_lossy(raw))?;
        let p = &f["payload"];
        if f["type"] == "session_meta"
            && p["cwd"] == "/workspace"
            && p["originator"] == "codex-tui"
            && p["source"].get("subagent").is_none()
            && uuid(&p["id"])
        {
            found = Some(text(&p["id"]).to_owned());
        }
        Ok(false)
    })?;
    Ok(found)
}

#[derive(Default)]
struct Discovery {
    visited: usize,
    files: usize,
    candidate: Option<(PathBuf, String)>,
    multiple: bool,
}

// No path-based readdir between validating and descending a worker directory.
// nix::dir is not enabled in the workspace.
struct Directory(*mut libc::DIR);
impl Drop for Directory {
    fn drop(&mut self) {
        // SAFETY: this stream is solely owned and came from successful fdopendir.
        unsafe {
            libc::closedir(self.0);
        }
    }
}
impl Directory {
    fn new(file: File) -> Result<Self> {
        let fd = file.into_raw_fd();
        // SAFETY: fd is an open, owned directory. Ownership transfers only on success.
        let ptr = unsafe { libc::fdopendir(fd) };
        if ptr.is_null() {
            let error = io::Error::last_os_error();
            let _ = nix::unistd::close(fd);
            return Err(error.into());
        }
        Ok(Self(ptr))
    }
    fn next(&mut self) -> Result<Option<(&OsStr, u8)>> {
        Errno::clear();
        // SAFETY: no concurrent access. The borrow of the name ends before the next read.
        let entry = unsafe { libc::readdir(self.0) };
        if entry.is_null() {
            return if Errno::last_raw() == 0 {
                Ok(None)
            } else {
                Err(io::Error::last_os_error().into())
            };
        }
        // SAFETY: readdir returned a valid dirent with a NUL-terminated d_name.
        let (name, kind) = unsafe { (CStr::from_ptr((*entry).d_name.as_ptr()), (*entry).d_type) };
        Ok(Some((OsStr::from_bytes(name.to_bytes()), kind)))
    }
}

impl Discovery {
    fn visit(&mut self, root: &Path, path: &Path, depth: u8) -> Result<()> {
        check(depth <= 4, LIMIT)?;
        let file = open_beneath(root, path, true)
            .map_err(|e| if depth == 0 { positive_absence(e) } else { e })?;
        let mut dir = Directory::new(file)?;
        while let Some((name, mut kind)) = dir.next()? {
            if name == "." || name == ".." {
                continue;
            }
            self.visited += 1;
            check(self.visited <= 10000, LIMIT)?;
            let child = path.join(name);
            if kind == libc::DT_UNKNOWN {
                let meta = open_contained_source(root, &child)?.metadata()?;
                kind = if meta.is_dir() {
                    libc::DT_DIR
                } else if meta.is_file() {
                    libc::DT_REG
                } else {
                    continue;
                };
            }
            match kind {
                libc::DT_LNK => {
                    return Err(StoreError::Diagnostic {
                        code: "ACTIVITY_SOURCE_ESCAPE",
                        message: "ACTIVITY_SOURCE_ESCAPE".into(),
                        line: None,
                    });
                }
                libc::DT_DIR => self.visit(root, &child, depth + 1)?,
                libc::DT_REG if name.as_bytes().ends_with(b".jsonl") => {
                    self.files += 1;
                    let file = open_contained_source(root, &child)?;
                    if let Some(id) = codex_id(&file, stamp(&file)?)? {
                        self.multiple |= self.candidate.replace((child, id)).is_some();
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    fn find(mut self, root: &Path) -> Result<(PathBuf, String)> {
        self.visit(root, &root.join(".codex/sessions"), 0)?;
        if self.multiple {
            return Err(StoreError::Diagnostic {
                code: "NATIVE_CONVERSATION_UNBOUND",
                message: "NATIVE_CONVERSATION_UNBOUND".into(),
                line: None,
            });
        }
        self.candidate
            .ok_or(StoreError::Invalid(if self.files == 0 {
                MISSING
            } else {
                "NATIVE_CONVERSATION_UNBOUND"
            }))
    }
}

pub(super) fn resolve(
    base: &Path,
    session: &Value,
    prior: Option<(&ResolvedSource, Version)>,
) -> Result<(ResolvedSource, File)> {
    let e = &session["execution"];
    let id = text(&session["id"]);
    let provider = text(&session["provider"]);
    check(
        e["executor"] == "orbstack-container" && e["workerId"] == id && e["sessionId"] == id,
        "NATIVE_EXECUTION_UNBOUND",
    )?;
    let root = state_root(base, id)?;
    let binding = binding_path(base, id)?;
    let bound = read_binding(&binding)?.unwrap_or_default();
    check(
        bound.is_null()
            || bound["sessionId"] == id
                && bound["provider"] == provider
                && bound
                    .get("executionId")
                    .is_none_or(|v| *v == e["executionId"]),
        CONFLICT,
    )?;
    let (path, native) = match provider {
        "claude" => {
            let native = claude_id(&root, &bound, id)?;
            (root.join(claude_path(&native)), native)
        }
        "codex" if bound.is_null() => Discovery::default().find(&root)?,
        "codex" => (
            root.join(jsjson::node_utf8(text(&bound["relativePath"])).as_ref()),
            text(&bound["nativeSessionId"]).to_owned(),
        ),
        _ => return Err(StoreError::Invalid("CONTAINER_NATIVE_SOURCE_UNSUPPORTED")),
    };
    let file = open_contained_source(&root, &path).map_err(|e| {
        // A newly discovered rollout vanishing during verification is a race.
        // Only a positively checked expected path can authorize fallback.
        if provider == "codex" && bound.is_null() {
            e
        } else {
            positive_absence(e)
        }
    })?;
    if provider == "codex" {
        let current = stamp(&file)?;
        let verified = prior.is_some_and(|(source, old)| {
            old == current
                && source.path == path
                && source.native_session_id == native
                && source.provider == provider
                && source.execution_id == e["executionId"]
        });
        if !verified {
            check(
                codex_id(&file, current)?.as_deref() == Some(&native),
                CONFLICT,
            )?;
        }
    }
    let relative = path
        .strip_prefix(&root)
        .map_err(|_| StoreError::Invalid(CONFLICT))?
        .to_str()
        .ok_or(StoreError::Invalid(INVALID))?;
    let value = json!({"sessionId":id,"provider":provider,"nativeSessionId":native,"relativePath":relative,"executionId":e["executionId"]});
    if bound.is_null() || provider == "claude" && value != bound {
        files::write_atomic_private_file(&binding, jsjson::stringify(&value)?)?;
    }
    let generation = super::index(session.get("generation").unwrap_or(&e["generation"]));
    Ok((
        ResolvedSource {
            root,
            path,
            native_session_id: native,
            session_id: id.into(),
            provider: provider.into(),
            generation,
            execution_id: text(&e["executionId"]).to_owned(),
        },
        file,
    ))
}

pub(super) fn drop_binding(base: &Path, id: &str) -> Result<()> {
    files::optional(fs::remove_file(binding_path(base, id)?))?;
    Ok(())
}
