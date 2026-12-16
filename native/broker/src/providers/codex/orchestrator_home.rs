use super::super::{pretty, replace_settings, resolve};
use super::{ProviderError, Result, settings};
use crate::{jsjson, store::files};
use parking_lot::Mutex;
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, symlink},
    path::{Path, PathBuf},
};

const SHARED: &[&str] = &[
    "auth.json",
    "AGENTS.md",
    "RTK.md",
    "skills",
    "plugins",
    "rules",
    "prompts",
    "memories",
    "sessions",
    "archived_sessions",
    "thread-writer-locks",
    "session_index.jsonl",
    "history.jsonl",
    "shell_snapshots",
    "attachments",
    "generated_images",
];
const MARKER: &str = "# Cyberdeck managed first-party Remote Control configuration\n";
const HOOKS_MARKER: &str = "hooks.json.cyberdeck-managed";

fn read(path: &Path) -> Result<String> {
    Ok(String::from_utf8_lossy(&files::optional(fs::read(path))?.unwrap_or_default()).into_owned())
}
fn invalid(path: &Path) -> ProviderError {
    ProviderError::new(format!(
        "Invalid Codex settings at {}; check the file syntax",
        path.display()
    ))
}

pub struct CodexOrchestratorHome {
    pub source_directory: PathBuf,
    pub directory: PathBuf,
    tail: Mutex<()>,
}
impl CodexOrchestratorHome {
    pub fn new(source: &Path) -> Result<Self> {
        let source_directory = resolve(source)?;
        Ok(Self {
            directory: source_directory.join("cyberdeck-orchestrator"),
            source_directory,
            tail: Mutex::new(()),
        })
    }
    /// Run on the launch blocking worker; never read or copy login contents.
    pub fn prepare(&self) -> Result<()> {
        let _guard = self.tail.lock();
        let auth = self.source_directory.join("auth.json");
        if !files::optional(fs::metadata(&auth))?.is_some_and(|m| m.is_file()) {
            return Err(ProviderError::new(format!(
                "Codex orchestrator RC needs the existing file-backed login at {}",
                auth.display()
            )));
        }
        if files::optional(fs::symlink_metadata(&self.directory))?.is_some_and(|m| !m.is_dir()) {
            return Err(ProviderError::new(format!(
                "Codex orchestrator home is not an independent directory: {}",
                self.directory.display()
            )));
        }
        files::ensure_private_directory(&self.directory)?;
        for name in ["sessions", "archived_sessions", "thread-writer-locks"] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(self.source_directory.join(name))?;
        }
        for &name in SHARED {
            let from = self.source_directory.join(name);
            if files::optional(fs::symlink_metadata(&from))?.is_none() {
                continue;
            }
            let to = self.directory.join(name);
            match symlink(&from, &to) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if !self.matches_link(name, &fs::symlink_metadata(&to)?)? {
                        return Err(self.independent(name));
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        self.prepare_settings()
    }

    fn matches_link(&self, name: &str, entry: &fs::Metadata) -> Result<bool> {
        Ok(entry.is_symlink()
            && resolve(
                &self
                    .directory
                    .join(fs::read_link(self.directory.join(name))?),
            )? == self.source_directory.join(name))
    }
    fn independent(&self, name: &str) -> ProviderError {
        ProviderError::new(format!(
            "Codex orchestrator home contains an independent {name}: {}",
            self.directory.join(name).display()
        ))
    }
    fn managed(&self, name: &str) -> Result<bool> {
        let path = self.directory.join(name);
        let Some(entry) = files::optional(fs::symlink_metadata(&path))? else {
            return Ok(false);
        };
        if self.matches_link(name, &entry)? {
            return Ok(false);
        }
        if entry.is_file()
            && if name == "config.toml" {
                read(&path)?.starts_with(MARKER)
            } else {
                read(&self.directory.join(HOOKS_MARKER))? == self.source_directory.to_string_lossy()
            }
        {
            return Ok(true);
        }
        Err(self.independent(name))
    }

    fn prepare_settings(&self) -> Result<()> {
        let config_path = self.source_directory.join("config.toml");
        let hooks_path = self.source_directory.join("hooks.json");
        let config = read(&config_path)?;
        let hooks = read(&hooks_path)?;
        let dest = self.directory.join("config.toml");
        let existing = self.managed("config.toml")?;
        self.managed("hooks.json")?;
        let source = settings::parse(&config).ok_or_else(|| invalid(&config_path))?;
        let saved = if existing {
            Some(settings::parse(&read(&dest)?).ok_or_else(|| invalid(&dest))?)
        } else {
            None
        };
        let managed = settings::configure(source, saved)?;
        let mut hooks = jsjson::document(if hooks.is_empty() {
            r#"{"hooks":{}}"#
        } else {
            &hooks
        })
        .map_err(|_| invalid(&hooks_path))?;
        if let Some(events) = hooks.get_mut("hooks").and_then(|v| v.as_object_mut()) {
            for groups in events.values_mut() {
                let groups = groups.as_array_mut().ok_or_else(|| invalid(&hooks_path))?;
                for group in groups.iter_mut() {
                    if !group.is_object() {
                        return Err(invalid(&hooks_path));
                    }
                    if group["hooks"].is_null() {
                        group["hooks"] = serde_json::json!([]);
                    }
                    let items = group["hooks"]
                        .as_array_mut()
                        .ok_or_else(|| invalid(&hooks_path))?;
                    items.retain(|hook| !headroom(hook["command"].as_str().unwrap_or_default()));
                }
                groups.retain(|g| g["hooks"].as_array().is_some_and(|a| !a.is_empty()));
            }
        }
        // Ownership precedes either replacement, allowing interrupted legacy-link migrations.
        replace_settings(
            &self.directory.join(HOOKS_MARKER),
            &self.source_directory.to_string_lossy(),
            false,
        )?;
        replace_settings(&dest, &format!("{MARKER}{managed}"), false)?;
        replace_settings(&self.directory.join("hooks.json"), &pretty(&hooks)?, false)
    }
}

fn headroom(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | 'ſ' | 'K');
    lower.match_indices("headroom").any(|(i, _)| {
        !lower[..i].chars().next_back().is_some_and(word)
            && !lower[i + 8..]
                .chars()
                .next()
                .is_some_and(|c| word(c) && c != '_')
    })
}
