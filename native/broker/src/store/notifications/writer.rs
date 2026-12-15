use super::super::bindings::node;
use super::*;
use std::{fs::File, time::Instant};

/// Shared by the feed's two append-only logs. Node descriptor failures
/// name the operation without a path. Metadata for cache reuse is optional
/// and must never prevent the sync after a successful write.
pub(in crate::store) fn append_synced(mut file: File, bytes: Vec<u8>) -> Result<Option<Version>> {
    let written = (|| {
        file.write_all(&bytes)
            .map_err(|e| node::failure(e.into(), "write", None))?;
        let version = file.metadata().ok().map(Version::from);
        file.sync_all()
            .map_err(|e| node::failure(e.into(), "fsync", None))?;
        Ok(version)
    })();
    files::close(file).map_err(|e| node::failure(e, "close", None))?;
    written
}

impl OrchestratorNotificationStore {
    pub(super) fn persist(
        &mut self,
        clock: &dyn Stamps,
        op: &str,
        payload: Value,
    ) -> Result<Value> {
        self.persist_until(clock, op, payload, None)
    }
    fn persist_until(
        &mut self,
        clock: &dyn Stamps,
        op: &str,
        mut payload: Value,
        deadline: Option<Instant>,
    ) -> Result<Value> {
        let check_deadline = || {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(StoreError::Invalid("CONTROL_PLANE_TIMEOUT"));
            }
            Ok(())
        };
        check_deadline()?;
        let id = clock.id();
        payload["schemaVersion"] = json!(1);
        payload["recordId"] = json!(id);
        payload["persistedAt"] = json!(clock.now());
        payload["recordType"] = json!(format!("orchestrator-notification.{op}"));
        let row = wire::parse("notification", &payload)?;
        if self.record_ids.contains(&id) {
            return Err(StoreError::diagnostic(
                "DUPLICATE_RECORD_ID",
                "Duplicate notification record ID",
                None,
            ));
        }
        let cid = string(row.get("notification").unwrap_or(&row), "controllerId")?;
        let bytes = wire::line(&row)?;
        // Never start the next mutation after budget expiry. Once a write
        // starts, finish syncing it even when the caller has gone away.
        check_deadline()?;
        self.uncertain = true;
        let file =
            files::open_private_append_file(&self.path).map_err(|e| node::open(e, &self.path))?;
        check_deadline()?;
        if self.boundary.tail_bytes != 0 {
            // The re-encoded complete_bytes may include replacement characters.
            file.set_len(self.boundary.committed_bytes)
                .map_err(|e| node::failure(e.into(), "ftruncate", None))?;
        }
        check_deadline()?;
        let len = bytes.len() as u64;
        let written = append_synced(file, bytes)?;
        self.boundary.tail_bytes = 0;
        self.boundary.committed_bytes += len;
        self.boundary.complete_bytes += len;
        self.boundary.lines += 1;
        self.record_ids.insert(id);
        self.controllers
            .entry(cid.to_owned())
            .or_default()
            .apply(row.clone())?;
        self.version = written;
        self.uncertain = written.is_none();
        Ok(row)
    }

    pub(crate) fn consume(
        &mut self,
        clock: &dyn Stamps,
        cid: &str,
        key: &str,
        deadline: Instant,
    ) -> Result<bool> {
        let Some((id, cursor)) = self
            .records(cid)
            .find(|r| pending(r) && r["dedupeKey"] == key)
            .map(|r| (r["id"].clone(), r["cursor"].clone()))
        else {
            return Ok(false);
        };
        // A crash or timeout between the syncs leaves this target pending.
        self.persist_until(
            clock,
            "deliver",
            json!({"controllerId":cid,"ids":[id],"via":"wait","at":clock.now()}),
            Some(deadline),
        )?;
        self.persist_until(
            clock,
            "acknowledge",
            json!({"controllerId":cid,"throughCursor":cursor,"ids":[id],"at":clock.now()}),
            Some(deadline),
        )?;
        Ok(true)
    }
}
