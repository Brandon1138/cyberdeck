use super::super::{ProviderError, Result, pretty, replace_settings};
use crate::{jsjson, store::files};
use parking_lot::Mutex;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub struct AntigravityWorkspaceTrust {
    pub settings_path: PathBuf,
    tail: Mutex<()>,
}
impl AntigravityWorkspaceTrust {
    pub fn new(settings_path: PathBuf) -> Self {
        Self {
            settings_path,
            tail: Mutex::new(()),
        }
    }
    pub fn for_home(home: &Path) -> Self {
        Self::new(home.join(".gemini/antigravity-cli/settings.json"))
    }
    /// Blocking preparation. Keep the read/check/replace serialized across launches.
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
        let _guard = self.tail.lock();
        let canonical = canonicalize(cwd).map_err(|e| ProviderError::io_at(e, "realpath", cwd))?;
        let path = &self.settings_path;
        let invalid = || {
            ProviderError::coded(
                "ANTIGRAVITY_TRUST_CONFIG_INVALID",
                format!(
                    "Antigravity workspace trust config is invalid at {}",
                    path.display()
                ),
            )
        };
        let bytes =
            files::optional(fs::read(path)).map_err(|e| ProviderError::io_at(e, "open", path))?;
        let mut settings =
            jsjson::document(&String::from_utf8_lossy(bytes.as_deref().unwrap_or(b"{}")))
                .map_err(|_| invalid())?;
        let obj = settings.as_object_mut().ok_or_else(invalid)?;
        let workspaces = obj
            .entry("trustedWorkspaces")
            .or_insert_with(|| serde_json::json!([]))
            .as_array_mut()
            .ok_or_else(invalid)?;
        if !workspaces.iter().all(|v| v.is_string()) {
            return Err(invalid());
        }
        let entry = jsjson::from_utf16(canonical.to_string_lossy().encode_utf16());
        if !workspaces.iter().any(|v| v == &entry) {
            workspaces.push(entry.into());
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            replace_settings(path, &pretty(&settings)?, true)?;
        }
        Ok(canonical)
    }
}
