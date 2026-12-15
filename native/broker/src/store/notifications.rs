use super::files;
use super::{
    Result, StoreError, complete_jsonl_lines, lines::Boundary, list, number, replay::Log, string,
    wire,
};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Validate every complete envelope. Preserve TS's error precedence: a
/// malformed log wins over an earlier semantic error applying that log.
pub fn read_notification_log(
    path: &Path,
    mut apply: impl FnMut(Value) -> Result<()>,
) -> Result<Boundary> {
    let mut ids = super::seen_ids::SeenIds::default();
    let mut applied = Ok(());
    let boundary = complete_jsonl_lines(path, |line, n| {
        let row = Log::Notification.record(line, n, &mut ids)?;
        if applied.is_ok() {
            applied = apply(row).map_err(|e| e.at(n));
        }
        Ok(())
    })?;
    applied?;
    Ok(boundary)
}

struct Controller {
    keys: HashSet<String>,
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
            keys: HashSet::new(),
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
const DROP_ORDER: [&str; 8] = [
    "progress",
    "budget",
    "risk",
    "attention",
    "handoff",
    "settled",
    "delivery",
    "intervention",
];

fn pending(row: &Value) -> bool {
    row.get("acknowledgedAt").is_none()
}
fn invalid(message: &str) -> StoreError {
    StoreError::diagnostic("STORE_CORRUPT", message, None)
}
fn check(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(invalid(message))
    }
}
impl Controller {
    fn apply(&mut self, mut row: Value) -> Result<()> {
        match string(&row, "recordType")? {
            "orchestrator-notification.append" | "orchestrator-notification.replace" => {
                let item = row["notification"].take();
                let id = string(&item, "id")?;
                check(
                    number(&item, "cursor") == self.head + 1
                        && !self.records.contains_key(id)
                        && pending(&item)
                        && item.get("noticedAt").is_none()
                        && list(&item, "deliveredVia").is_empty(),
                    "Invalid appended notification state",
                )?;
                if let Some(replaces) = row["replacesId"].as_str() {
                    let old = self
                        .records
                        .shift_remove(replaces)
                        .ok_or_else(|| invalid("Invalid notification replacement"))?;
                    check(
                        pending(&old)
                            && old.get("dedupeKey").is_some()
                            && old["dedupeKey"] == item["dedupeKey"],
                        "Invalid notification replacement",
                    )?;
                }
                check(
                    self.records.values().filter(|r| pending(r)).count() < 200,
                    "Notification capacity exceeded without a drop",
                )?;
                if let Some(key) = item["dedupeKey"].as_str() {
                    self.keys.insert(key.to_owned());
                }
                self.records.insert(id.into(), item);
                self.head += 1;
            }
            "orchestrator-notification.acknowledge" => {
                let cursor = number(&row, "throughCursor");
                let ids: HashSet<_> = list(&row, "ids").iter().filter_map(Value::as_str).collect();
                for id in &ids {
                    check(
                        self.records
                            .get(*id)
                            .is_some_and(|r| number(r, "cursor") <= cursor),
                        "Selective acknowledgement references an invalid notification",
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
                    let item = self
                        .records
                        .get_mut(id)
                        .ok_or_else(|| invalid("Delivery references an unknown notification"))?;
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
                    check(
                        self.records.shift_remove(id).as_ref().is_some_and(pending),
                        "Drop references a non-pending notification",
                    )?;
                    self.total += 1;
                    self.since_ack += 1;
                }
            }
            "orchestrator-notification.notice" => {
                self.noticed = number(&row, "cursor");
                check(
                    self.noticed <= self.head,
                    "Notice cursor exceeds inbox head",
                )?;
                self.at = Some(string(&row, "at")?.to_owned());
            }
            "orchestrator-notification.policy" => self.policy = row["policy"].take(),
            _ => return Err(super::corrupt()),
        }
        Ok(())
    }
}

pub struct OrchestratorNotificationStore {
    path: PathBuf,
    record_ids: HashSet<String>,
    controllers: HashMap<String, Controller>,
    pub boundary: Boundary,
}
impl OrchestratorNotificationStore {
    pub fn load(directory: &Path) -> Result<Self> {
        let mut controllers = HashMap::<String, Controller>::new();
        let path = directory.join("orchestration/orchestrator-notifications-v1.jsonl");
        let mut record_ids = HashSet::new();
        let boundary = read_notification_log(&path, |row| {
            record_ids.insert(string(&row, "recordId")?.to_owned());
            let id = string(row.get("notification").unwrap_or(&row), "controllerId")?;
            controllers.entry(id.to_owned()).or_default().apply(row)
        })?;
        Ok(Self {
            path,
            record_ids,
            controllers,
            boundary,
        })
    }
    pub fn controllers(&self) -> Vec<&str> {
        let mut keys: Vec<_> = self.controllers.keys().map(String::as_str).collect();
        keys.sort_by(|a, b| crate::jsjson::utf16_units(a).cmp(crate::jsjson::utf16_units(b)));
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
        self.records(id)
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
        self.records(id).filter(|v| pending(v)).count()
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
pub trait Stamps: Send + Sync {
    fn id(&self) -> String;
    fn now(&self) -> String;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dedupe {
    Once,
    Replace,
}
/// A transaction owns a freshly replayed log under the state-directory writer.
/// Discard the transaction on error, including an uncertain sync/close.
impl OrchestratorNotificationStore {
    fn records(&self, cid: &str) -> impl Iterator<Item = &Value> {
        self.controllers
            .get(cid)
            .into_iter()
            .flat_map(|c| c.records.values())
    }
    fn persist(&mut self, clock: &dyn Stamps, op: &str, mut payload: Value) -> Result<Value> {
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
        let mut file = files::open_private_append_file(&self.path)?;
        if self.boundary.tail_bytes != 0 {
            // The re-encoded complete_bytes may include replacement characters.
            file.set_len(self.boundary.committed_bytes)?;
        }
        file.write_all(&bytes)?;
        files::sync_and_close(file)?;
        self.boundary.tail_bytes = 0;
        self.boundary.committed_bytes += bytes.len() as u64;
        self.boundary.complete_bytes += bytes.len() as u64;
        self.boundary.lines += 1;
        self.record_ids.insert(id);
        self.controllers
            .entry(cid.to_owned())
            .or_default()
            .apply(row.clone())?;
        Ok(row)
    }

    pub(crate) fn append(
        &mut self,
        clock: &dyn Stamps,
        mut draft: Value,
        dedupe: Dedupe,
    ) -> Result<Value> {
        let cid = string(&draft, "controllerId")?.to_owned();
        let state = self.controllers.get(&cid);
        let key = draft["dedupeKey"].as_str();
        let matching = key.and_then(|k| {
            self.records(&cid)
                .find(|r| pending(r) && r["dedupeKey"] == k)
        });
        if dedupe == Dedupe::Once && key.is_some_and(|k| state.is_some_and(|c| c.keys.contains(k)))
        {
            let mut out = json!({"outcome":"duplicate"});
            if let Some(row) = matching.or_else(|| {
                self.records(&cid)
                    .find(|r| r["dedupeKey"] == draft["dedupeKey"])
            }) {
                out["record"] = row.clone();
            }
            out["dropped"] = json!(0);
            return Ok(out);
        }
        let replace = matching
            .filter(|_| dedupe == Dedupe::Replace)
            .map(|r| r["id"].clone());
        let id = clock.id();
        draft["id"] = json!(id);
        draft["cursor"] = json!(self.head_cursor(&cid) + 1);
        if draft.get("createdAt").is_none() {
            draft["createdAt"] = json!(clock.now());
        }
        draft["deliveredVia"] = json!([]);
        draft["schemaVersion"] = json!(1);
        if let Some(obj) = draft.as_object_mut() {
            obj.shift_remove("noticedAt");
            obj.shift_remove("acknowledgedAt");
        }
        // Validate even before a capacity drop can commit.
        let mut envelope = wire::parse(
            "notification",
            &json!({
                "schemaVersion":1,"recordId":id,"persistedAt":draft["createdAt"],
                "recordType":"orchestrator-notification.append","notification":draft
            }),
        )?;
        check(
            !state.is_some_and(|c| c.records.contains_key(&id)),
            "Duplicate notification ID",
        )?;
        let mut dropped = 0;
        let op = if let Some(old) = replace {
            envelope["replacesId"] = old;
            "replace"
        } else {
            if self.pending_count(&cid) >= 200 {
                let victim = self
                    .records(&cid)
                    .filter(|r| pending(r))
                    .min_by_key(|r| DROP_ORDER.iter().position(|k| r["kind"] == *k))
                    .ok_or_else(super::corrupt)?["id"]
                    .clone();
                self.persist(
                    clock,
                    "drop",
                    json!({"controllerId":cid,"ids":[victim],"reason":"capacity","at":clock.now()}),
                )?;
                dropped = 1;
            }
            "append"
        };
        let row = self.persist(clock, op, envelope)?;
        Ok(
            json!({"outcome":if op=="replace"{"replaced"}else{"appended"},"record":row["notification"],"dropped":dropped}),
        )
    }
    pub(crate) fn ack(
        &mut self,
        clock: &dyn Stamps,
        cid: &str,
        through: u64,
        ids: Option<&[Value]>,
    ) -> Result<bool> {
        let rows: Vec<_> = self
            .records(cid)
            .filter(|r| {
                pending(r)
                    && ids.map_or_else(
                        || number(r, "cursor") <= through,
                        |ids| ids.contains(&r["id"]),
                    )
            })
            .collect();
        if rows.is_empty()
            && (ids.is_some() || number(&self.dropped(cid), "sinceAcknowledged") == 0)
        {
            return Ok(false);
        }
        let mut payload = json!({"controllerId":cid,"throughCursor":through,"at":clock.now()});
        if ids.is_some() {
            payload["throughCursor"] = json!(rows.last().map(|r| number(r, "cursor")));
            payload["ids"] = Value::Array(rows.into_iter().map(|r| r["id"].clone()).collect());
        }
        self.persist(clock, "acknowledge", payload)?;
        Ok(true)
    }
    pub(crate) fn deliver(
        &mut self,
        clock: &dyn Stamps,
        cid: &str,
        ids: &[Value],
        via: &str,
    ) -> Result<()> {
        let changed: Vec<_> = self
            .records(cid)
            .filter(|row| {
                ids.contains(&row["id"])
                    && (!list(row, "deliveredVia").iter().any(|v| v == via)
                        || row.get("noticedAt").is_none())
            })
            .map(|r| r["id"].clone())
            .collect();
        if !changed.is_empty() {
            self.persist(
                clock,
                "deliver",
                json!({"controllerId":cid,"ids":changed,"via":via,"at":clock.now()}),
            )?;
        }
        Ok(())
    }
    pub(crate) fn consume(&mut self, clock: &dyn Stamps, cid: &str, key: &str) -> Result<bool> {
        let Some(id) = self
            .records(cid)
            .find(|r| pending(r) && r["dedupeKey"] == key)
            .map(|r| r["id"].clone())
        else {
            return Ok(false);
        };
        // A crash between these two syncs must leave the target pending.
        self.persist(
            clock,
            "deliver",
            json!({"controllerId":cid,"ids":[id],"via":"wait","at":clock.now()}),
        )?;
        self.ack(clock, cid, 0, Some(&[id]))
    }
    pub(crate) fn notice(&mut self, clock: &dyn Stamps, cid: &str, cursor: u64) -> Result<()> {
        check(
            cursor <= self.head_cursor(cid),
            "Notice cursor exceeds inbox head",
        )?;
        self.persist(
            clock,
            "notice",
            json!({"controllerId":cid,"cursor":cursor,"at":clock.now()}),
        )?;
        Ok(())
    }
    pub(crate) fn configure(
        &mut self,
        clock: &dyn Stamps,
        cid: &str,
        patch: &Value,
    ) -> Result<Value> {
        let mut policy = self.policy(cid);
        if let Some(fields) = patch.as_object().filter(|o| !o.is_empty()) {
            for (key, value) in fields {
                policy[key] = value.clone();
            }
            self.persist(clock, "policy", json!({"controllerId":cid,"policy":policy}))?;
        }
        Ok(self.policy(cid))
    }
}
