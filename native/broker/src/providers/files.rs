//! Launch artifacts are ephemeral. Node chmods both directory and file,
//! and does not fsync. The trust store and transcript rebind instead use
//! same-directory rename without sync or chmod of the operator's home.
use super::Result;
use crate::{
    jsjson,
    store::{
        StoreError,
        files::{close, ensure_private_directory, optional},
    },
};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub struct LaunchFile {
    pub path: PathBuf,
    /// Exact UTF-8 to send to writeFile, with JSON already stringified.
    pub contents: String,
    pub mode: u32,
}

impl LaunchFile {
    pub fn write(&self) -> Result<()> {
        ensure_private_directory(parent(&self.path))?;
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(self.mode)
            .open(&self.path)?;
        file.write_all(self.contents.as_bytes())?;
        file.set_permissions(Permissions::from_mode(self.mode))?;
        close(file)
    }
}

pub struct SessionLaunchFiles(pub PathBuf);
impl Default for SessionLaunchFiles {
    fn default() -> Self {
        // Node os.tmpdir() uses this order on Unix, even on macOS.
        let tmp = ["TMPDIR", "TMP", "TEMP"]
            .into_iter()
            .filter_map(std::env::var_os)
            .find(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        Self(
            tmp.join(format!("cyberdeck-{}", nix::unistd::getuid()))
                .join("launch"),
        )
    }
}
impl SessionLaunchFiles {
    pub fn path(&self, id: &str, name: &str) -> Result<PathBuf> {
        // Session ids are broker-generated. Never let a malformed record
        // turn cleanup into a recursive removal of the root.
        if id.contains('/')
            || matches!(id, "" | "." | "..")
            || name.is_empty()
            || !Path::new(name)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(StoreError::Invalid("Invalid session launch file path"));
        }
        Ok(self.0.join(id).join(name))
    }
    pub fn plan(&self, id: &str, name: &str, contents: String) -> Result<LaunchFile> {
        Ok(LaunchFile {
            path: self.path(id, name)?,
            contents,
            mode: 0o600,
        })
    }
    pub fn write(&self, id: &str, name: &str, contents: &str) -> Result<PathBuf> {
        let file = self.plan(id, name, jsjson::node_utf8(contents).into_owned())?;
        file.write()?;
        Ok(file.path)
    }
    pub fn remove(&self, id: &str) -> Result<()> {
        let mut path = self.path(id, "_")?;
        path.pop();
        optional(fs::remove_dir_all(path))?;
        Ok(())
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

// Candidate for store/files.rs. write_atomic_private_file also chmods the
// parent and fsyncs both objects, neither appropriate for ~/.claude.json.
pub(super) fn replace_unsynced(path: &Path, contents: &str, private_parent: bool) -> Result<()> {
    if private_parent {
        ensure_private_directory(parent(path))?;
    } else {
        fs::create_dir_all(parent(path))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.{}.tmp", std::process::id(), Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(contents.as_bytes())?;
        close(file)?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub(super) fn read_text(path: &Path) -> io::Result<String> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut buf = vec![];
    File::open(path)?.take(LIMIT + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Provider settings exceed 16 MiB",
        ));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub(super) fn read_optional_config(path: &Path) -> Option<jsjson::Document> {
    jsjson::document(&read_text(path).ok()?).ok()
}
