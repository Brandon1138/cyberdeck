//! UUID metadata over immutable SHA-256 content. Writers publish content
//! first, then metadata, with a directory sync after each rename.
use super::{
    Result, files,
    jobs::{Sources, error, schema},
    replay, wire,
};
use crate::jsjson;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

const DEFAULT_LIMIT: u64 = 10 * 1024 * 1024;
const CORRUPT: &str = "ARTIFACT_CORRUPT";
const ESCAPE: &str = "ARTIFACT_PATH_ESCAPE";

pub struct ArtifactStore {
    root: PathBuf,
    max_write: u64,
    max_read: u64,
    sources: Sources,
}
#[derive(Debug)]
pub struct ResolvedArtifact {
    pub descriptor: Value,
    pub logical_kind: Option<String>,
    pub content: Vec<u8>,
}
impl ArtifactStore {
    pub fn new(state: &Path) -> Self {
        Self {
            root: state.join("artifacts"),
            max_write: DEFAULT_LIMIT,
            max_read: DEFAULT_LIMIT,
            sources: Sources::default(),
        }
    }
    pub fn with_limits(mut self, write: u64, read: u64) -> Self {
        self.max_write = write;
        self.max_read = read;
        self
    }
    pub fn with_sources(mut self, sources: Sources) -> Self {
        self.sources = sources;
        self
    }
    fn metadata_path(&self, id: &str) -> PathBuf {
        self.root.join("metadata").join(format!("{id}.json"))
    }
    fn content_path(&self, digest: &str) -> PathBuf {
        self.root.join("sha256").join(digest)
    }
    fn check_metadata_dirs(&self) -> Result<()> {
        for dir in [self.root.clone(), self.root.join("metadata")] {
            if files::optional(dir.symlink_metadata())?.is_some_and(|m| m.is_symlink()) {
                return Err(escape(&dir));
            }
        }
        Ok(())
    }
    /// Metadata keys: name, mediaType, optional logicalKind and producedByJobId.
    /// Returns {descriptor, logicalKind?}, in the same order as ArtifactStore.write.
    pub fn put(&self, bytes: &[u8], metadata: &Value) -> Result<Value> {
        let name = metadata["name"].as_str().unwrap_or_default();
        if wire::trim(name).is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\']) {
            return Err(error(
                "ARTIFACT_INVALID_NAME",
                format!("Unsafe artifact name {name}"),
            ));
        }
        let media = metadata["mediaType"].as_str().unwrap_or_default();
        if wire::trim(media).is_empty() {
            return Err(error(
                "ARTIFACT_INVALID_METADATA",
                "mediaType must not be empty",
            ));
        }
        if bytes.len() as u64 > self.max_write {
            return Err(error(
                "ARTIFACT_TOO_LARGE",
                format!(
                    "Artifact is {} bytes; limit is {}",
                    bytes.len(),
                    self.max_write
                ),
            ));
        }
        let id = self.sources.id();
        let uuid = &schema::schema("descriptor")["properties"]["id"];
        schema::parse_as(uuid, &json!(id), false)?;
        if let Some(job) = metadata.get("producedByJobId") {
            schema::parse_as(uuid, job, false)?;
        }
        let hash = wire::digest(bytes);
        let path = self.content_path(&hash);
        self.check_metadata_dirs()?;
        let dir = self.root.join("sha256");
        if files::optional(dir.symlink_metadata())?.is_some_and(|m| m.is_symlink()) {
            return Err(escape(&dir));
        }
        files::ensure_private_directory(&dir)?;
        files::ensure_private_directory(&self.root.join("metadata"))?;
        if let Some(file) = open(&path)? {
            let mut existing = Vec::new();
            file.take(bytes.len() as u64 + 1)
                .read_to_end(&mut existing)?;
            if existing != bytes {
                return Err(error(
                    CORRUPT,
                    format!("Digest collision at {}", path.display()),
                ));
            }
        } else {
            atomic(&path, bytes)?
        }
        let mut descriptor = json!({"schemaVersion":1,"id":id,"name":name,"mediaType":media,"byteLength":bytes.len(),"digest":format!("sha256:{hash}"),
            "content":{"kind":"file","path":jsjson::from_utf16(path.to_string_lossy().encode_utf16()),"mediaType":media}});
        if let Some(job) = metadata.get("producedByJobId") {
            descriptor["producedByJobId"] = job.clone()
        }
        descriptor["createdAt"] = self.sources.now().into();
        let descriptor = schema::parse("descriptor", &descriptor)?;
        let mut row = json!({"schemaVersion":1});
        let mut record = json!({"descriptor":descriptor});
        if let Some(kind) = metadata.get("logicalKind") {
            // This optional field is checked by Zod only after content
            // publication. Even an invalid kind can leave an unreferenced blob.
            let metadata_schema = json!({"type":"object","properties":{
                "logicalKind":{"type":"string","minLength":1}
            }});
            schema::parse_as(&metadata_schema, metadata, false)?;
            row["logicalKind"] = kind.clone();
            record["logicalKind"] = kind.clone();
        }
        row["descriptor"] = descriptor;
        atomic(&self.metadata_path(&id), &wire::line(&row)?)?;
        Ok(record)
    }
    pub fn get(&self, id: &str) -> Result<ResolvedArtifact> {
        if !schema::uuid(id) {
            return Err(error(
                "ARTIFACT_INVALID_ID",
                format!("Invalid artifact id {id}"),
            ));
        }
        self.check_metadata_dirs()?;
        let mut file = open(&self.metadata_path(id))?
            .ok_or_else(|| error("ARTIFACT_MISSING", format!("Artifact {id} does not exist")))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let raw = String::from_utf8_lossy(&bytes);
        let row = jsjson::document(&raw).map_err(|e| {
            error(
                CORRUPT,
                format!(
                    "Artifact {id} metadata is invalid JSON: {}",
                    replay::syntax(&raw, &e)
                ),
            )
        })?;
        if let Some(v) = row.get("schemaVersion").filter(|v| v.as_f64() != Some(1.0)) {
            let shown = match v {
                Value::String(s) => s.clone(),
                Value::Object(_) => "[object Object]".into(),
                _ => jsjson::stringify(v)?,
            };
            return Err(error(
                "SCHEMA_VERSION_UNSUPPORTED",
                format!("Unsupported artifact schema version {shown}"),
            ));
        }
        let invalid = || error(CORRUPT, format!("Artifact {id} metadata failed validation"));
        let descriptor = schema::parse("descriptor", &row["descriptor"]).map_err(|_| invalid())?;
        if descriptor["id"] != id
            || row
                .get("logicalKind")
                .is_some_and(|k| k.as_str().is_none_or(str::is_empty))
        {
            return Err(invalid());
        }
        if descriptor["content"]["kind"] != "file" {
            return Err(error(
                CORRUPT,
                format!("Stored artifact {id} is not a file reference"),
            ));
        }
        let path = self.inside(&descriptor)?;
        let hex = descriptor["digest"]
            .as_str()
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|s| {
                s.len() == 64
                    && s.bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            })
            .ok_or_else(|| error(CORRUPT, "Artifact digest is missing or invalid"))?;
        let expected = self.content_path(hex);
        if path != normal(&expected) {
            return Err(error(
                ESCAPE,
                format!("Artifact {id} references an unexpected path"),
            ));
        }
        let file = self.open_content(hex)?.ok_or_else(|| {
            error(
                "ARTIFACT_MISSING",
                format!("Artifact content {id} does not exist"),
            )
        })?;
        let info = file.metadata()?;
        if !info.is_file() {
            return Err(error(
                CORRUPT,
                format!("Artifact content {id} is not a file"),
            ));
        }
        if info.len() > self.max_read {
            return Err(error(
                "ARTIFACT_TOO_LARGE",
                format!(
                    "Artifact is {} bytes; read limit is {}",
                    info.len(),
                    self.max_read
                ),
            ));
        }
        if descriptor["byteLength"] != info.len() {
            return Err(error(
                CORRUPT,
                format!("Artifact {id} byte length does not match"),
            ));
        }
        let mut content = Vec::new();
        file.take(info.len().saturating_add(1))
            .read_to_end(&mut content)?;
        verify(&descriptor, &content)?;
        Ok(ResolvedArtifact {
            descriptor,
            logical_kind: row["logicalKind"].as_str().map(str::to_owned),
            content,
        })
    }
    // Metadata always names the lexical sha256 path. Reads can follow a
    // relocated directory or blob inside this state copy. Walk the resolved
    // target from the state descriptor, refusing subsequent substitutions.
    fn open_content(&self, hex: &str) -> Result<Option<File>> {
        use nix::{
            errno::Errno,
            fcntl::{OFlag, openat},
            sys::stat::Mode,
        };
        let state = self
            .root
            .parent()
            .ok_or_else(super::corrupt)?
            .canonicalize()?;
        let dir = self.root.join("sha256");
        let Some(resolved) = files::optional(dir.canonicalize())? else {
            return Ok(None);
        };
        resolved.strip_prefix(&state).map_err(|_| escape(&dir))?;
        let blob = resolved.join(hex);
        let Some(target) = files::optional(blob.canonicalize())? else {
            return Ok(None);
        };
        let relative = target.strip_prefix(&state).map_err(|_| escape(&blob))?;
        let mut fd = File::open(state)?;
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
        let mut components = relative.iter().peekable();
        while let Some(part) = components.next() {
            let mode = if components.peek().is_some() {
                flags | OFlag::O_DIRECTORY
            } else {
                flags
            };
            fd = match openat(&fd, part, mode, Mode::empty()) {
                Ok(next) => File::from(next),
                Err(Errno::ENOENT) => return Ok(None),
                Err(Errno::ELOOP | Errno::ENOTDIR) => return Err(escape(&dir)),
                Err(e) => return Err(std::io::Error::from(e).into()),
            };
        }
        Ok(Some(fd))
    }
    fn inside(&self, d: &Value) -> Result<PathBuf> {
        let decoded = jsjson::node_utf8(d["content"]["path"].as_str().unwrap_or_default());
        let path = Path::new(decoded.as_ref());
        let resolved = normal(path);
        if !resolved.starts_with(normal(&self.root)) {
            return Err(escape(path));
        }
        Ok(resolved)
    }
    pub fn resolve(&self, input: &Value) -> Result<Vec<u8>> {
        let d = schema::parse("descriptor", input)?;
        match d["content"]["kind"].as_str() {
            Some("external") => Err(error(
                "ARTIFACT_EXTERNAL_UNRESOLVED",
                "External artifact references are never fetched by the local store",
            )),
            Some("inline") => {
                let content = jsjson::node_utf8(super::string(&d["content"], "text")?)
                    .as_bytes()
                    .to_vec();
                if content.len() as u64 > self.max_read {
                    return Err(error(
                        "ARTIFACT_TOO_LARGE",
                        "Inline artifact exceeds read limit",
                    ));
                }
                if d["content"]["mediaType"] != d["mediaType"] {
                    return Err(error(CORRUPT, "Inline artifact media type mismatch"));
                }
                verify(&d, &content)?;
                Ok(content)
            }
            _ => {
                self.inside(&d)?;
                let stored = self.get(super::string(&d, "id")?)?;
                if stored.descriptor != d {
                    return Err(error(
                        CORRUPT,
                        "Artifact descriptor does not match metadata",
                    ));
                }
                Ok(stored.content)
            }
        }
    }
    pub fn list_ids(&self) -> Result<Vec<String>> {
        self.check_metadata_dirs()?;
        let mut ids = vec![];
        if let Some(entries) = files::optional(fs::read_dir(self.root.join("metadata")))? {
            for entry in entries {
                if let Some(id) = entry?
                    .file_name()
                    .to_str()
                    .and_then(|s| s.strip_suffix(".json"))
                    .filter(|s| schema::uuid(s))
                {
                    ids.push(id.to_owned())
                }
            }
        }
        ids.sort();
        Ok(ids)
    }
}
pub(super) fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        if c == Component::ParentDir {
            out.pop();
        } else {
            out.push(c)
        }
    }
    out
}
fn escape(path: &Path) -> super::StoreError {
    error(
        ESCAPE,
        format!("Artifact path escapes store root: {}", path.display()),
    )
}
fn open(path: &Path) -> Result<Option<File>> {
    match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Err(escape(path)),
        result => Ok(files::optional(result)?),
    }
}
fn verify(descriptor: &Value, bytes: &[u8]) -> Result<()> {
    if descriptor
        .get("byteLength")
        .is_some_and(|n| n != bytes.len())
    {
        return Err(error(CORRUPT, "Artifact byte length does not match"));
    }
    if descriptor
        .get("digest")
        .is_some_and(|v| v != &format!("sha256:{}", wire::digest(bytes)))
    {
        return Err(error(CORRUPT, "Artifact digest does not match"));
    }
    Ok(())
}
// Generic atomic writes use <path>.<uuid>.pending. Artifacts instead stage
// a hidden sibling and retain a failed pre-rename write as in TS.
fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or_else(super::corrupt)?;
    files::ensure_private_directory(dir)?;
    let tmp = dir.join(format!(".{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    files::sync_and_close(file)?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(tmp);
        return Err(e.into());
    }
    files::sync_and_close(File::open(dir)?)
}
