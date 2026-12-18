//! Provider-hook sidecars are private and atomically visible, intentionally unsynced.
use super::{Result, StoreError, attention, bindings::node, files, wire};
use crate::jsjson;
use serde_json::Value;
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path};

pub(crate) fn rewrite(root: &Path, session: &str, notice: Option<&Value>) -> Result<()> {
    super::require(wire::uuid(session))?;
    let parent = root.join("orchestrators");
    let dir = parent.join(session);
    let path = dir.join("notice.json");
    let Some(row) = notice else {
        files::optional(fs::remove_file(&path))
            .map_err(|e| node::failure(e.into(), "unlink", Some(&path)))?;
        return Ok(());
    };
    if row["sessionId"] != session {
        return Err(StoreError::Invalid(
            "Notice session does not match file owner",
        ));
    }
    let body = jsjson::stringify(row)?;
    for directory in [&parent, &dir] {
        files::ensure_private_directory(directory)
            .map_err(|e| node::failure(e, "mkdir", Some(directory)))?;
    }
    let tmp = dir.join(format!(".notice.json.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| node::failure(e.into(), "open", Some(&tmp)))?;
        file.write_all(body.as_bytes())
            .map_err(|e| node::failure(e.into(), "write", None))?;
        files::close(file).map_err(|e| node::failure(e, "close", None))?;
        fs::rename(&tmp, &path).map_err(|e| {
            let error = node::failure(e.into(), "rename", Some(&tmp));
            if let StoreError::Diagnostic { code, message, .. } = error {
                StoreError::diagnostic(code, format!("{message} -> '{}'", path.display()), None)
            } else {
                error
            }
        })?;
        Ok(())
    })();
    files::optional(fs::remove_file(&tmp))
        .map_err(|e| node::failure(e.into(), "unlink", Some(&tmp)))?;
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
        || row.get("via").is_some_and(|v| {
            !matches!(
                v.as_str(),
                Some("claude" | "codex" | "cursor" | "antigravity")
            )
        })
    {
        return None;
    }
    jsjson::js_number_to_index(&row["cursor"])
}
