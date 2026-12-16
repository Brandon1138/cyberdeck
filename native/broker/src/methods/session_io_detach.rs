//! Explicit controller detach history. Keep one write tail for records
//! and conditional clears. Reads never cache live eligibility.
use super::*;
use crate::store::lines::{self, Version};
use std::path::{Path, PathBuf};

pub(super) struct History {
    path: PathBuf,
    store: FleetDetachStore,
    last: Option<(Option<Version>, String, Option<String>)>,
}

impl History {
    pub fn new(root: &Path) -> Self {
        Self {
            path: root.join("ui/fleet-detaches.jsonl"),
            store: FleetDetachStore::new(root),
            last: None,
        }
    }
    pub fn record(&mut self, identity: &str, id: &str) -> Result<(), RpcError> {
        self.store.record(identity, id).map_err(store_error)?;
        self.last = None;
        Ok(())
    }
    fn latest(&mut self, identity: &str) -> Result<Option<String>, RpcError> {
        let stamp = lines::version(&self.path).map_err(store_error)?;
        if let Some((version, who, id)) = &self.last
            && *version == stamp
            && who == identity
        {
            return Ok(id.clone());
        }
        let id = self
            .store
            .latest_session_id(identity)
            .map_err(store_error)?;
        self.last = Some((stamp, identity.into(), id.clone()));
        Ok(id)
    }
    pub fn resolve(&mut self, core: &SessionCore, identity: &str) -> MethodResult {
        let Some(id) = self.latest(identity)? else {
            return Ok(json!({"status":"none"}));
        };
        let result = core.resolve_reattach_target(&id);
        if result["status"] == "stale" {
            self.store.clear(identity, &id).map_err(store_error)?;
            self.last = None;
        }
        Ok(result)
    }
}
