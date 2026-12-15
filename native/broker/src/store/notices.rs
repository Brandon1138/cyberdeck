//! Provider-hook sidecars are private and atomically visible, intentionally unsynced.
use super::{Result, StoreError, attention, files, wire};
use crate::jsjson;
use serde_json::Value;
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path};

pub(crate) fn rewrite(root: &Path, session: &str, notice: Option<&Value>) -> Result<()> {
    super::require(wire::uuid(session))?;
    let parent = root.join("orchestrators");
    let dir = parent.join(session);
    let path = dir.join("notice.json");
    let Some(row) = notice else {
        files::optional(fs::remove_file(path))?;
        return Ok(());
    };
    if row["sessionId"] != session {
        return Err(StoreError::Invalid(
            "Notice session does not match file owner",
        ));
    }
    let body = jsjson::stringify(row)?;
    files::ensure_private_directory(&parent)?;
    files::ensure_private_directory(&dir)?;
    let tmp = dir.join(format!(".notice.json.{}.tmp", uuid::Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(body.as_bytes())?;
        files::close(file)?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    files::optional(fs::remove_file(tmp))?;
    result
}

pub(crate) fn shown(root: &Path, session: &str) -> Option<u64> {
    if !wire::uuid(session) {
        return None;
    }
    let body = fs::read(
        root.join("orchestrators")
            .join(session)
            .join("notice-shown.json"),
    )
    .ok()?;
    let row = jsjson::document(&String::from_utf8_lossy(&body)).ok()?;
    if row["schemaVersion"] != 1
        || !attention::timestamp(row["shownAt"].as_str()?)
        || row
            .get("via")
            .is_some_and(|v| !matches!(v.as_str(), Some("claude" | "codex" | "cursor")))
    {
        return None;
    }
    jsjson::js_number_to_index(&row["cursor"])
}
