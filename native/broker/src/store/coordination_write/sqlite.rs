//! Offline authority selection and live fencing. The v1 path is either the
//! regular journal, or a relative link to a private generation *directory*.
//! Even old clients that append without reading cannot open that as a file.
pub(crate) mod db;
mod migration;
#[cfg(test)]
mod tests;

use super::super::{
    Result, StoreError, files,
    lines::{self, Version},
};
use db::Database;
pub(crate) use migration::transition;
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const GUARD: &str = "coordination-sqlite.guard";
const SHADOW: &str = "coordination-sqlite.shadow";
const HOLD: StoreError =
    StoreError::Changed("Coordination store selection requires offline verification");

fn directory(path: &Path) -> Result<()> {
    let m = path.symlink_metadata()?;
    if !m.is_dir() || m.uid() != nix::unistd::geteuid().as_raw() || m.mode() & 0o7777 != 0o700 {
        return Err(HOLD);
    }
    Ok(())
}

fn private(m: &fs::Metadata) -> Result<()> {
    if !m.is_file()
        || m.uid() != nix::unistd::geteuid().as_raw()
        || m.mode() & 0o7777 != 0o600
        || m.nlink() != 1
    {
        return Err(HOLD);
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    id: Uuid,
    dev: u64,
    ino: u64,
}

impl Selection {
    fn name(&self) -> String {
        format!("coordination-sqlite-{}", self.id)
    }
    // Require a directory even if the target is missing. A legacy
    // O_CREAT append must never recreate a dangling target as a regular file.
    fn target(&self) -> PathBuf {
        PathBuf::from(format!("{}/.", self.name()))
    }
    fn database(&self, path: &Path) -> PathBuf {
        path.with_file_name(self.name()).join("store.sqlite")
    }
    pub(super) fn committed_stamp(&self, path: &Path) -> Result<Version> {
        let current = db::committed_stamp(&self.database(path))?;
        if (current.dev, current.ino) != (self.dev, self.ino) {
            return Err(HOLD);
        }
        Ok(current)
    }
    fn stamp(&self, path: &Path) -> Result<Version> {
        let db = self.database(path);
        directory(db.parent().ok_or(HOLD)?)?;
        let m = db.symlink_metadata()?;
        private(&m)?;
        if (m.dev(), m.ino()) != (self.dev, self.ino) {
            return Err(HOLD);
        }
        Ok(m.into())
    }
    fn read(path: &Path, name: &str) -> Result<Option<Self>> {
        let control = path.with_file_name(name);
        let Some(meta) = files::optional(control.symlink_metadata())? else {
            return Ok(None);
        };
        private(&meta)?;
        if meta.len() > 512 {
            return Err(HOLD);
        }
        directory(path.parent().ok_or(HOLD)?)?;
        let selection: Self = serde_json::from_slice(&fs::read(&control)?)?;
        if Version::from(control.symlink_metadata()?) != Version::from(meta) {
            return Err(HOLD);
        }
        selection.stamp(path)?;
        Ok(Some(selection))
    }
    pub(crate) fn open(&self, path: &Path) -> Result<Database> {
        let db = Database::open(&self.database(path), self.id)?;
        if db.version() != self.stamp(path)? {
            return Err(HOLD);
        }
        Ok(db)
    }
    pub(crate) fn reader(&self, path: &Path) -> Result<Database> {
        let db = Database::reader(&self.database(path), self.id)?;
        if db.version() != self.stamp(path)? {
            return Err(HOLD);
        }
        Ok(db)
    }
}

pub(crate) fn selected(path: &Path) -> Result<Option<Selection>> {
    let selection = Selection::read(path, GUARD)?;
    let metadata = files::optional(path.symlink_metadata())?;
    // A lost selector and lost guard do not turn a retained generation
    // into an empty v1 store. Only scan the directory on a missing path.
    if metadata.is_none()
        && let Some(entries) = files::optional(fs::read_dir(path.parent().ok_or(HOLD)?))?
    {
        for entry in entries {
            if let Some(name) = entry?.file_name().to_str()
                && (name == SHADOW || name.starts_with("coordination-sqlite-"))
            {
                return Err(HOLD);
            }
        }
    }
    match &selection {
        Some(s)
            if metadata.as_ref().is_some_and(|m| m.is_symlink())
                && fs::read_link(path)?.as_os_str() == s.target().as_os_str()
                && files::optional(path.with_file_name(SHADOW).symlink_metadata())?.is_none() =>
        {
            Ok(selection)
        }
        None if metadata.as_ref().is_none_or(|m| m.is_file()) => Ok(None),
        _ => Err(HOLD),
    }
}

pub(crate) fn stamp(path: &Path) -> Result<Option<Version>> {
    match selected(path)? {
        Some(selection) => selection.stamp(path).map(Some),
        None => lines::version(path),
    }
}

// Reconcile interrupted rollback journals under lifetime ownership before continuity
// evidence readers run. No read-only caller may recover or create a database.
pub(crate) fn prepare(root: &Path) -> Result<()> {
    let path = super::super::WorkerCoordinationStore::new(root).path;
    if selected(&path)?.is_some() {
        files::with_journal_exclusivity(&path, || {
            let selection = selected(&path)?.ok_or(HOLD)?;
            selection.open(&path)?.close()
        })?;
    }
    Ok(())
}

pub(super) struct Shadow {
    db: Database,
    selection: Selection,
}

impl Shadow {
    pub(super) fn start(path: &Path) -> Result<Option<Self>> {
        let Some(selection) = Selection::read(path, SHADOW)? else {
            return Ok(None);
        };
        let db = selection.open(path)?;
        migration::compare(&db, path)?;
        Ok(Some(Self { db, selection }))
    }
    pub(super) fn append(
        &mut self,
        path: &Path,
        row: &serde_json::Value,
        bytes: &[u8],
    ) -> Result<()> {
        if Selection::read(path, SHADOW)?.as_ref() != Some(&self.selection) {
            return Err(HOLD);
        }
        self.db.append(row, bytes)
    }
}

// Shadow errors cannot undo, refuse or manufacture an authoritative receipt.
// Never resume a failed shadow until a new startup validates the whole cut.
pub(super) fn shadow_result<T>(result: Result<Option<T>>) -> Option<T> {
    result.unwrap_or_else(|error| {
        eprintln!(
            "Coordination SQLite shadow disabled after {}. Verify the mirror offline.",
            error.code()
        );
        None
    })
}
