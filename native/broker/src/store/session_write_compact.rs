//! Atomic catalog rewrites, including threshold-crossing mutations.
use super::*;
use crate::store::files::{self, ensure_private_directory};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;
use uuid::Uuid;

fn space_failure(error: &StoreError) -> bool {
    matches!(error,StoreError::Io(e) if matches!(e.raw_os_error(),Some(libc::ENOSPC|libc::EDQUOT)))
        || error.code() == "ENOSPC"
}

impl SessionStore {
    pub(super) fn sync_directory(&self) -> Result<()> {
        files::sync_and_close(File::open(self.path().parent().ok_or(CHANGED)?)?)
    }
    pub(super) fn ready_to_compact(&self) -> bool {
        self.retry_at.is_none_or(|at| Instant::now() >= at)
    }
    /// Explicit retention rewrites are mandatory, including on low space.
    pub fn compact(&mut self, records: &[Value]) -> Result<()> {
        let retained = records.iter().map(normalize).collect::<Result<Vec<_>>>()?;
        self.run(|s| {
            if s.index.is_none() {
                s.read(false)?;
            }
            let expected = s.index.as_ref().ok_or(CHANGED)?.file;
            s.rewrite(&retained, expected, &mut false)
        })
    }

    pub(super) fn rewrite_current(&mut self) -> Result<Value> {
        let records = self.read(true)?;
        let index = self.index.as_ref().ok_or(CHANGED)?;
        let before = json!({"lines":index.lines,"bytes":index.bytes()});
        self.rewrite(&records, index.file, &mut false)?;
        let bytes = self.synced.ok_or(CHANGED)?.size;
        Ok(json!({"before":before,"after":{"lines":records.len(),"bytes":bytes}}))
    }

    /// Offline maintenance caller holds the broker lock for this operation.
    pub fn compact_current_catalog(&mut self) -> Result<Value> {
        self.run(|s| s.rewrite_current())
    }

    /// Startup uses the ratio alone. Return whether a replacement was published.
    pub fn compact_if_needed(&mut self) -> Result<bool> {
        let result = self.run(|s| {
            if s.index.is_none() {
                s.read(false)?;
            }
            let index = s.index.take().ok_or(CHANGED)?;
            s.check(index.file)?;
            if index.bytes() > 4 * index.live && s.ready_to_compact() {
                s.try_compact(&index, None)
            } else {
                s.index = Some(index);
                Ok(false)
            }
        });
        self.release_records();
        result
    }
    pub(super) fn try_compact(
        &mut self,
        prior: &Index,
        mutation: Option<(&str, Option<&Value>)>,
    ) -> Result<bool> {
        let mut records = self.read(true)?;
        let expected = self.index.as_ref().ok_or(CHANGED)?.file;
        if prior.file != expected {
            return Err(CHANGED);
        }
        if let Some((id, data)) = mutation {
            let found = records.iter().position(|v| v["id"] == id);
            match (found, data) {
                (Some(i), Some(v)) => records[i] = v.clone(),
                (None, Some(v)) => records.push(v.clone()),
                (Some(i), None) => {
                    records.remove(i);
                }
                (None, None) => {}
            }
        }
        let mut sync_failed = false;
        let outcome = self.rewrite(&records, expected, &mut sync_failed);
        self.finish_maintenance(expected, sync_failed, outcome)
    }

    fn finish_maintenance(
        &mut self,
        expected: Option<Version>,
        sync_failed: bool,
        outcome: Result<()>,
    ) -> Result<bool> {
        match outcome {
            Ok(()) => Ok(true),
            Err(error) if space_failure(&error) && !sync_failed && !self.needs_sync => {
                self.check(expected)?;
                self.retry_at = Some(Instant::now() + Duration::from_secs(60));
                tracing::warn!("Session catalog compaction deferred for 60s: {error}");
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    // Unlike ordinary atomic replacement we must keep the original descriptor
    // through publication and check the inode again after the directory fsync.
    fn rewrite(
        &mut self,
        records: &[Value],
        expected: Option<Version>,
        sync_failed: &mut bool,
    ) -> Result<()> {
        let path = self.path().to_owned();
        let dir = path.parent().ok_or(CHANGED)?;
        ensure_private_directory(dir)?;
        let mut bytes = 0u64;
        let mut headers = Vec::with_capacity(records.len());
        for record in records {
            let id = Uuid::new_v4().to_string();
            let at = timestamp();
            bytes += encode(&id, &at, record)?.len() as u64;
            headers.push((id, at));
        }
        let stats = nix::sys::statfs::statfs(dir).map_err(io::Error::from)?;
        if (stats.blocks_available() as i128) * (stats.block_size() as i128) < i128::from(bytes) {
            return Err(StoreError::Diagnostic {
                code: "ENOSPC",
                message: format!(
                    "Insufficient disk space for session catalog ({bytes} bytes required)"
                ),
                line: None,
            });
        }
        let temp = dir.join(format!("catalog.jsonl.compact-{}", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        let mut pending = true;
        let result = (|| -> Result<()> {
            for ((id, at), record) in headers.iter().zip(records) {
                file.write_all(&encode(id, at, record)?)?;
            }
            let written = Version::from(file.metadata()?);
            file.sync_all().inspect_err(|_| *sync_failed = true)?;
            self.check(expected)?;
            fs::rename(&temp, &path)?;
            pending = false;
            self.needs_sync = true;
            self.sync_directory()?;
            let published = Version::from(file.metadata()?);
            if written.size != published.size || written.mtime_ns != published.mtime_ns {
                return Err(CHANGED);
            }
            self.check(Some(published))?;
            self.synced = Some(published);
            self.needs_sync = false;
            self.index = None;
            // A rewritten inode invalidates the decoded catalog as well.
            self.release_records();
            Ok(())
        })();
        if pending
            && let Ok(meta) = file.metadata()
            && let Ok(Some(v)) = version(&temp)
        {
            let ours = Version::from(meta);
            if ours.dev == v.dev
                && ours.ino == v.ino
                && let Err(e) = fs::remove_file(temp)
            {
                tracing::warn!("Session catalog temp removal failed: {e}");
            }
        }
        if let Err(e) = files::close(file) {
            tracing::warn!("Session catalog temp close failed: {e}");
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn released_catalog_keeps_reference_proofs_and_rehydrates_exact_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = SessionStore::new(dir.path());
        let oracle =
            crate::jsjson::document(include_str!("../../tests/fixtures/store/ts/expected.json"))?;
        store.put(&oracle["sessions"][1])?;
        let mut row = store.load()?.remove(0);
        let id = string(&row, "id")?.to_owned();
        assert_eq!(store.visible_ids()?, [id.clone()].into());
        assert!(!store.compact_if_needed()?);
        let proof = store.index.as_ref().unwrap().tail.clone();
        row["name"] = "updated".into();
        store.put(&row)?;
        let text = fs::read_to_string(store.path())?;
        let append = crate::jsjson::document(text.lines().last().unwrap())?;
        for key in FIELDS {
            assert!(append["snapshot"][key]["sha256"].is_string());
        }
        let index = store.index.as_ref().unwrap();
        assert!(Arc::ptr_eq(&proof, &index.entries[&id].evidence[0]));
        assert_eq!(store.load()?, [row]);
        store.release_records();
        store.delete(&id)?;
        assert!(store.visible_ids()?.is_empty());
        Ok(())
    }

    #[test]
    fn maintenance_may_defer_only_space_errors_before_publication_and_never_fsync() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(dir.path());
        let fail = |code| Err(StoreError::Io(io::Error::from_raw_os_error(code)));
        for code in [libc::ENOSPC, libc::EDQUOT] {
            assert!(store.finish_maintenance(None, true, fail(code)).is_err());
            store.needs_sync = true;
            assert!(store.finish_maintenance(None, false, fail(code)).is_err());
            store.needs_sync = false;
        }
        assert!(
            store
                .finish_maintenance(None, false, fail(libc::EIO))
                .is_err()
        );
        assert!(store.ready_to_compact());
        let before = Instant::now();
        assert!(
            !store
                .finish_maintenance(None, false, fail(libc::EDQUOT))
                .unwrap()
        );
        assert!(store.retry_at.unwrap() >= before + Duration::from_secs(60));
        assert!(!store.ready_to_compact());
        files::open_private_append_file(store.path()).unwrap();
        assert_eq!(
            store
                .finish_maintenance(None, false, fail(libc::ENOSPC))
                .unwrap_err()
                .to_string(),
            "Session catalog changed"
        );
    }
}
