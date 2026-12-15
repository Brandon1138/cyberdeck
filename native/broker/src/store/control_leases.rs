//! Worktree leases only. The runtime owns one manager and serializes
//! operations through &mut self. Reuse R2's validated lease envelopes.
use super::{
    LeaseStore, Result,
    jobs::{Sources, error, iso, schema},
    string,
};
use crate::jsjson;
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::path::Path;

pub struct WorktreeLeaseManager {
    store: LeaseStore,
    records: IndexMap<String, Value>,
    sources: Sources,
    ttl: u64,
}
impl WorktreeLeaseManager {
    pub fn new(root: &Path, sources: Sources) -> Self {
        Self {
            store: LeaseStore::new(root),
            records: IndexMap::new(),
            sources,
            ttl: 30000,
        }
    }
    pub fn with_default_ttl(mut self, ms: u64) -> Result<Self> {
        if ms == 0 || ms > jsjson::MAX_SAFE_INTEGER {
            return Err(error("INVALID_TTL", "defaultTtlMs must be positive"));
        }
        self.ttl = ms;
        Ok(self)
    }
    fn persist(&mut self, row: Value) -> Result<Value> {
        let id = string(&row["lease"], "leaseId")?.to_owned();
        self.store.append(&json!({"schemaVersion":1,"recordType":"lease.snapshot","eventId":self.sources.id(),"persistedAt":self.sources.now(),"state":row}))?;
        let grant = grant(&row);
        self.records.insert(id, row);
        Ok(grant)
    }
    fn expired(&self, row: &Value) -> bool {
        row["lease"]["expiresAt"]
            .as_str()
            .and_then(jsjson::date_parse_ms)
            .is_some_and(|at| at <= self.sources.ms())
    }
    fn released(&mut self, mut row: Value, reason: &str) -> Result<Value> {
        if row["lease"]["state"] == "released" {
            return Ok(grant(&row));
        }
        // A live grant preserves insertion order. LeaseStore normalizes
        // releasedAt before expiresAt only in the persisted snapshot.
        row["lease"]["state"] = "released".into();
        row["lease"]["releasedAt"] = self.sources.now().into();
        if row.get("orphanedAt").is_some() {
            row["orphanReason"] = reason.into()
        }
        self.persist(row)
    }
    pub fn recover(&mut self) -> Result<Vec<Value>> {
        self.records.clear();
        for row in self.store.load()? {
            self.records
                .insert(string(&row["lease"], "leaseId")?.to_owned(), row);
        }
        let mut evidence = vec![];
        for mut row in self
            .records
            .values()
            .filter(|r| r["lease"]["state"] == "held")
            .cloned()
            .collect::<Vec<_>>()
        {
            if self.expired(&row) {
                self.released(row, "expired during startup recovery")?;
                continue;
            }
            if row.get("orphanedAt").is_none() {
                row["orphanedAt"] = self.sources.now().into();
                row["orphanReason"] = "Broker restarted; prior lease owner is unverifiable".into();
                self.persist(row.clone())?;
            }
            evidence.push(json!({"leaseId":row["lease"]["leaseId"],"canonicalKey":row["canonicalKey"],"ownerKey":row["ownerKey"],"manualRemediationRequired":true,
                "guidance":"Inspect the worktree and owner job; then explicitly resolve the orphan. Cyberdeck performs no Git cleanup."}));
        }
        Ok(evidence)
    }
    fn newest(&self, key: &Value) -> u64 {
        self.records
            .values()
            .filter(|r| &r["canonicalKey"] == key)
            .filter_map(|r| r["fencingToken"].as_u64())
            .max()
            .unwrap_or(0)
    }
    pub fn acquire(&mut self, p: &Value) -> Result<Value> {
        let owner = match (p.get("holderJobId"), p.get("holderSessionId")) {
            (Some(job), None) => {
                schema::parse_as(
                    &schema::schema("descriptor")["properties"]["id"],
                    job,
                    false,
                )?;
                format!("job:{}", string(p, "holderJobId")?)
            }
            (None, Some(_)) => format!("session:{}", string(p, "holderSessionId")?),
            _ => {
                return Err(error(
                    "INVALID_OWNER",
                    "Exactly one job or session owner is required",
                ));
            }
        };
        let ttl = ttl_ms(p.get("ttlMs"), self.ttl)?;
        let canonical = |k| -> Result<String> {
            // Node resolves dot segments before following symlinks.
            let input = jsjson::node_utf8(string(p, k)?);
            let absolute = std::env::current_dir()?.join(input.as_ref());
            let path = std::fs::canonicalize(super::artifacts::normal(&absolute))?;
            Ok(jsjson::from_utf16(path.to_string_lossy().encode_utf16()))
        };
        let repo = canonical("repositoryPath")?;
        let tree = canonical("worktreePath")?;
        let key = format!("{repo}\0{tree}");
        let mut orphan = false;
        let mut conflict = false;
        for row in self
            .records
            .values()
            .filter(|r| r["canonicalKey"] == key && r["lease"]["state"] == "held")
            .cloned()
            .collect::<Vec<_>>()
        {
            if self.expired(&row) {
                self.released(row, "expired before acquisition")?;
                continue;
            }
            orphan |= row.get("orphanedAt").is_some();
            conflict |= p["access"] == "workspace-write" || row["access"] == "workspace-write";
        }
        if orphan {
            return Err(error(
                "LEASE_ORPHANED",
                format!("Target {key} has unresolved orphaned ownership"),
            ));
        }
        if conflict {
            return Err(error(
                "LEASE_CONFLICT",
                format!("Conflicting lease already holds {key}"),
            ));
        }
        let token = self.newest(&json!(key)) + 1;
        let now = self.sources.now();
        let mut lease = json!({"schemaVersion":1,"leaseId":self.sources.id(),"repositoryPath":repo,"worktreePath":tree});
        for k in ["branch", "holderJobId", "holderSessionId"] {
            if let Some(v) = p.get(k) {
                lease[k] = v.clone()
            }
        }
        lease["state"] = "held".into();
        lease["acquiredAt"] = json!(now);
        lease["expiresAt"] = expiry(&now, ttl)?.into();
        self.persist(json!({"schemaVersion":1,"lease":lease,"access":p["access"],"canonicalRepositoryPath":repo,"canonicalWorktreePath":tree,
            "canonicalKey":key,"fencingToken":token,"ownerKey":owner,"lastRenewedAt":now}))
    }
    fn current(&self, g: &Value) -> Result<Value> {
        let id = string(&g["lease"], "leaseId")?;
        let row = self
            .records
            .get(id)
            .ok_or_else(|| error("LEASE_NOT_FOUND", format!("Unknown lease {id}")))?;
        if !["fencingToken", "ownerKey", "canonicalKey"]
            .iter()
            .all(|&k| row[k] == g[k])
        {
            return Err(error(
                "STALE_LEASE",
                "Lease owner or fencing token is stale",
            ));
        }
        Ok(row.clone())
    }
    pub fn renew(&mut self, g: &Value, ttl: Option<u64>) -> Result<Value> {
        let ttl = ttl_ms(ttl.map(Value::from).as_ref(), self.ttl)?;
        let mut row = self.current(g)?;
        if row.get("orphanedAt").is_some() || self.expired(&row) {
            if self.expired(&row) {
                self.released(row, "expired before renewal")?;
            }
            return Err(error(
                "STALE_LEASE",
                "Expired or orphaned lease cannot be renewed",
            ));
        }
        let at = self.sources.now();
        row["lease"]["expiresAt"] = expiry(&at, ttl)?.into();
        row["lastRenewedAt"] = at.into();
        self.persist(row)
    }
    pub fn validate(&mut self, g: &Value) -> Result<bool> {
        let Ok(row) = self.current(g) else {
            return Ok(false);
        };
        if row["lease"]["state"] != "held" || row.get("orphanedAt").is_some() {
            return Ok(false);
        }
        if self.expired(&row) {
            self.released(row, "expired during validation")?;
            return Ok(false);
        }
        Ok(row["fencingToken"] == self.newest(&row["canonicalKey"]))
    }
    pub fn release(&mut self, g: &Value) -> Result<Value> {
        let row = self
            .current(g)
            .map_err(|_| error("STALE_LEASE", "Lease owner or fence is stale"))?;
        if self.newest(&row["canonicalKey"]) > super::number(&row, "fencingToken") {
            return Err(error(
                "STALE_LEASE",
                "A newer fencing token owns this target",
            ));
        }
        self.released(row, "released by current owner")
    }
    pub fn resolve_orphan(&mut self, g: &Value, confirmed: bool) -> Result<Value> {
        let row = self.current(g)?;
        if row.get("orphanedAt").is_none() {
            return Err(error("STALE_LEASE", "Lease is not orphaned"));
        }
        if !confirmed {
            return Err(error(
                "LEASE_ORPHANED",
                "Explicit operator confirmation is required",
            ));
        }
        self.released(row, "orphan manually resolved after operator verification")
    }
    pub fn assess_orphan_cleanup(&self, g: &Value) -> Result<Value> {
        self.current(g)?;
        // TS defaults to dirty without a Git inspection port.
        Ok(
            json!({"safeToDelete":false,"dirty":true,"guidance":"Worktree has user changes; refuse cleanup. Inspect and resolve manually."}),
        )
    }
    pub fn find_by_owner(&self, owner: &str) -> Vec<Value> {
        self.records
            .values()
            .filter(|r| r["ownerKey"] == owner && r["lease"]["state"] == "held")
            .map(grant)
            .collect()
    }
    pub fn find_by_job(&self, job: &str) -> Vec<Value> {
        self.records
            .values()
            .filter(|r| r["lease"]["holderJobId"] == job && r["lease"]["state"] == "held")
            .map(grant)
            .collect()
    }
}
fn grant(r: &Value) -> Value {
    json!({"lease":r["lease"],"access":r["access"],"canonicalKey":r["canonicalKey"],"fencingToken":r["fencingToken"],"ownerKey":r["ownerKey"]})
}
fn ttl_ms(ms: Option<&Value>, default: u64) -> Result<u64> {
    ms.map_or(Some(default), jsjson::js_number_to_index)
        .filter(|n| *n > 0)
        .ok_or_else(|| error("INVALID_TTL", "ttlMs must be positive"))
}
fn expiry(now: &str, ttl: u64) -> Result<String> {
    let s = iso(jsjson::date_parse_ms(now).ok_or_else(super::corrupt)? + ttl as i64);
    if s.is_empty() {
        return Err(error("INTERNAL_ERROR", "Invalid time value"));
    }
    Ok(s)
}
