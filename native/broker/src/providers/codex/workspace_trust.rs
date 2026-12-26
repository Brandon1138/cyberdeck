use super::{ProviderError, Result};
use crate::store::files;
use parking_lot::Mutex;
use std::{
    fmt::Write as _,
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub struct CodexWorkspaceTrust {
    pub config_path: PathBuf,
    tail: Mutex<()>,
}
impl CodexWorkspaceTrust {
    pub fn new(config_path: PathBuf) -> Self {
        Self {
            config_path,
            tail: Mutex::new(()),
        }
    }
    pub fn for_home(home: &Path) -> Self {
        Self::new(home.join(".codex/config.toml"))
    }
    /// Blocking preparation. The caller must gate this on an exact operator grant.
    pub fn trust(&self, cwd: &Path) -> Result<PathBuf> {
        self.trust_with(cwd, Path::canonicalize)
    }

    /// An execution owner can supply its own exact canonicalization, e.g.
    /// for a guest path which cannot be resolved on the host.
    pub fn trust_with(
        &self,
        cwd: &Path,
        canonicalize: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
    ) -> Result<PathBuf> {
        self.trust_guarded(cwd, canonicalize, |_| Ok(true))
    }

    pub(crate) fn trust_guarded(
        &self,
        cwd: &Path,
        canonicalize: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
        authorize: impl FnOnce(&Path) -> Result<bool>,
    ) -> Result<PathBuf> {
        let _guard = self.tail.lock();
        let canonical = canonicalize(cwd).map_err(|e| ProviderError::io_at(e, "realpath", cwd))?;
        let path = canonical.to_string_lossy();
        let source = files::optional(fs::read(&self.config_path))
            .map_err(|e| ProviderError::io_at(e, "open", &self.config_path))?
            .unwrap_or_default();
        let original = source;
        let source = String::from_utf8_lossy(&original);
        let mut quoted = String::from("\"");
        for ch in path.chars() {
            match ch {
                '"' | '\\' => {
                    quoted.push('\\');
                    quoted.push(ch);
                }
                '\0'..='\x1f' | '\x7f' => {
                    let _ = write!(quoted, "\\u{:04X}", ch as u32);
                }
                _ => quoted.push(ch),
            }
        }
        quoted.push('"');
        let basic = format!("[projects.{quoted}]");
        let literal = format!("[projects.'{path}']");
        if source.split(['\r', '\n', '\u{2028}', '\u{2029}']).any(|s| {
            let s = s.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            s.starts_with(&basic) || s.starts_with(&literal)
        }) {
            return Ok(canonical);
        }
        if !authorize(&canonical)? {
            return Ok(canonical);
        }
        if files::optional(fs::read(&self.config_path))?.unwrap_or_default() != original {
            return Err(ProviderError::new(
                "Codex settings changed during trust authorization",
            ));
        }
        if let Some(dir) = self.config_path.parent() {
            fs::create_dir_all(dir)?;
        }
        let sep = if source.is_empty() || source.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        // appendFile preserves the existing operator file and directory permissions.
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.config_path)
            .map_err(|e| ProviderError::io_at(e, "open", &self.config_path))?;
        file.write_all(format!("{sep}\n{basic}\ntrust_level = \"trusted\"\n").as_bytes())?;
        files::close(file)?;
        Ok(canonical)
    }
}
