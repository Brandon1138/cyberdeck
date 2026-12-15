use super::{
    Result, StoreError, complete_jsonl_lines, coordination::versions, lines::Boundary, list,
    number, require, string, wire,
};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Validate every complete envelope. Preserve TS's error precedence: a
/// malformed log wins over an earlier semantic error applying that log.
pub fn read_notification_log(
    path: &Path,
    mut apply: impl FnMut(Value) -> Result<()>,
) -> Result<Boundary> {
    let mut ids = super::seen_ids::SeenIds::default();
    let mut applied = Ok(());
    let boundary = complete_jsonl_lines(path, |line, n| {
        let mut parse = || -> Result<Value> {
            let raw = serde_json::from_str(line)?;
            versions(&raw)?;
            let row = wire::parse("notification", &raw)?;
            if !ids.insert(string(&row, "recordId")?)? {
                return Err(StoreError::Invalid("DUPLICATE_RECORD_ID"));
            }
            Ok(row)
        };
        let row = parse().map_err(|e| e.at(n))?;
        if applied.is_ok() {
            applied = apply(row).map_err(|e| e.at(n));
        }
        Ok(())
    })?;
    applied?;
    Ok(boundary)
}

struct Controller {
    records: IndexMap<String, Value>,
    head: u64,
    noticed: u64,
    at: Option<String>,
    total: u64,
    since_ack: u64,
    policy: Value,
}
impl Default for Controller {
    fn default() -> Self {
        Self {
            records: IndexMap::new(),
            head: 0,
            noticed: 0,
            at: None,
            total: 0,
            since_ack: 0,
            policy: wire::parse("policy", &json!({})).expect("policy defaults"),
        }
    }
}
fn pending(row: &Value) -> bool {
    row.get("acknowledgedAt").is_none()
}
impl Controller {
    fn apply(&mut self, mut row: Value) -> Result<()> {
        match string(&row, "recordType")? {
            "orchestrator-notification.append" | "orchestrator-notification.replace" => {
                let item = row["notification"].take();
                let id = string(&item, "id")?;
                require(
                    number(&item, "cursor") == self.head + 1
                        && !self.records.contains_key(id)
                        && pending(&item)
                        && item.get("noticedAt").is_none()
                        && list(&item, "deliveredVia").is_empty(),
                )?;
                if let Some(replaces) = row["replacesId"].as_str() {
                    let old = self
                        .records
                        .shift_remove(replaces)
                        .ok_or_else(super::corrupt)?;
                    require(
                        pending(&old)
                            && old.get("dedupeKey").is_some()
                            && old["dedupeKey"] == item["dedupeKey"],
                    )?;
                }
                require(self.records.values().filter(|r| pending(r)).count() < 200)?;
                self.records.insert(id.into(), item);
                self.head += 1;
            }
            "orchestrator-notification.acknowledge" => {
                let cursor = number(&row, "throughCursor");
                let ids: HashSet<_> = list(&row, "ids").iter().filter_map(Value::as_str).collect();
                for id in &ids {
                    require(
                        self.records
                            .get(*id)
                            .is_some_and(|r| number(r, "cursor") <= cursor),
                    )?;
                }
                for (id, item) in &mut self.records {
                    if pending(item)
                        && (if ids.is_empty() {
                            number(item, "cursor") <= cursor
                        } else {
                            ids.contains(id.as_str())
                        })
                    {
                        item["acknowledgedAt"] = row["at"].clone();
                    }
                }
                self.since_ack = 0;
                // Cursor order is insertion order. Retain the newest 100 acknowledgements.
                let mut excess = self
                    .records
                    .values()
                    .filter(|r| !pending(r))
                    .count()
                    .saturating_sub(100);
                self.records.retain(|_, r| {
                    if excess > 0 && !pending(r) {
                        excess -= 1;
                        false
                    } else {
                        true
                    }
                });
            }
            "orchestrator-notification.deliver" => {
                for id in list(&row, "ids").iter().filter_map(Value::as_str) {
                    let item = self.records.get_mut(id).ok_or_else(super::corrupt)?;
                    let via = item["deliveredVia"]
                        .as_array_mut()
                        .ok_or_else(super::corrupt)?;
                    if !via.contains(&row["via"]) {
                        via.push(row["via"].clone());
                    }
                    if item.get("noticedAt").is_none() {
                        item["noticedAt"] = row["at"].clone();
                    }
                }
            }
            "orchestrator-notification.drop" => {
                for id in list(&row, "ids").iter().filter_map(Value::as_str) {
                    require(self.records.shift_remove(id).as_ref().is_some_and(pending))?;
                    self.total += 1;
                    self.since_ack += 1;
                }
            }
            "orchestrator-notification.notice" => {
                self.noticed = number(&row, "cursor");
                require(self.noticed <= self.head)?;
                self.at = Some(string(&row, "at")?.to_owned());
            }
            "orchestrator-notification.policy" => self.policy = row["policy"].take(),
            _ => return Err(super::corrupt()),
        }
        Ok(())
    }
}

pub struct OrchestratorNotificationStore {
    controllers: HashMap<String, Controller>,
    pub boundary: Boundary,
}
impl OrchestratorNotificationStore {
    pub fn load(directory: &Path) -> Result<Self> {
        let mut controllers = HashMap::<String, Controller>::new();
        let boundary = read_notification_log(
            &directory.join("orchestration/orchestrator-notifications-v1.jsonl"),
            |row| {
                let id = string(row.get("notification").unwrap_or(&row), "controllerId")?;
                controllers.entry(id.to_owned()).or_default().apply(row)
            },
        )?;
        Ok(Self {
            controllers,
            boundary,
        })
    }
    pub fn controllers(&self) -> Vec<&str> {
        let mut keys: Vec<_> = self.controllers.keys().map(String::as_str).collect();
        keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        keys
    }
    pub fn list_pending(
        &self,
        id: &str,
        after: u64,
        limit: usize,
        kinds: Option<&[&str]>,
        severities: Option<&[&str]>,
    ) -> Vec<Value> {
        self.controllers
            .get(id)
            .into_iter()
            .flat_map(|c| c.records.values())
            .filter(|row| {
                pending(row)
                    && number(row, "cursor") > after
                    && kinds.is_none_or(|ks| ks.iter().any(|k| row["kind"] == *k))
                    && severities.is_none_or(|ss| ss.iter().any(|s| row["severity"] == *s))
            })
            .take(limit.min(50))
            .cloned()
            .collect()
    }
    pub fn pending_count(&self, id: &str) -> usize {
        self.controllers
            .get(id)
            .map_or(0, |c| c.records.values().filter(|v| pending(v)).count())
    }
    pub fn head_cursor(&self, id: &str) -> u64 {
        self.controllers.get(id).map_or(0, |c| c.head)
    }
    pub fn notice_state(&self, id: &str) -> Value {
        let state = self.controllers.get(id);
        let mut result = json!({"lastNoticedCursor":state.map_or(0,|c|c.noticed),"headCursor":self.head_cursor(id)});
        if let Some(at) = state.and_then(|c| c.at.as_ref()) {
            result["lastNoticedAt"] = at.clone().into();
        }
        result
    }
    pub fn dropped(&self, id: &str) -> Value {
        let state = self.controllers.get(id);
        json!({"total":state.map_or(0,|c|c.total),"sinceAcknowledged":state.map_or(0,|c|c.since_ack)})
    }
    pub fn policy(&self, id: &str) -> Value {
        self.controllers
            .get(id)
            .map_or_else(|| Controller::default().policy, |c| c.policy.clone())
    }
}
