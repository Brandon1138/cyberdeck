use super::{
    JournalFold, Result, StoreError, ValidatedJournal, list, number, require, string, wire,
};
use indexmap::{IndexMap, IndexSet};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const RESIDENT: &str = "resident:strigoi";
#[derive(Default)]
struct Bindings {
    latest: IndexMap<String, Value>,
    keys_by_session: HashMap<String, HashSet<String>>,
    legacy_resident: bool,
}
impl Bindings {
    fn remove_index(&mut self, key: &str) -> Result<()> {
        if let Some(old) = self.latest.get(key) {
            let id = string(old, "sessionId")?;
            if let Some(keys) = self.keys_by_session.get_mut(id) {
                keys.remove(key);
                if keys.is_empty() {
                    self.keys_by_session.remove(id);
                }
            }
        }
        Ok(())
    }

    fn find(&self, id: &str) -> Option<&Value> {
        let keys = self.keys_by_session.get(id)?;
        if keys.len() == 1 {
            return self.latest.get(keys.iter().next()?);
        }
        // A rebind must not change first-binding order for legacy duplicates.
        self.latest.values().find(|row| row["sessionId"] == id)
    }
}
struct Ordinary;
impl JournalFold for Ordinary {
    type State = Bindings;
    fn fold(&self, state: &mut Bindings, line: &str, _: usize) -> Result<()> {
        if wire::trim(line).is_empty() {
            return Ok(());
        }
        let raw = crate::jsjson::document(line).map_err(|e| {
            StoreError::diagnostic("STORE_CORRUPT", super::replay::syntax(line, &e), None)
        })?;
        if raw["key"] == RESIDENT || raw["kind"] == "resident" {
            state.legacy_resident = true;
        } else if let Ok(reset) = wire::parse("reset", &raw) {
            let key = string(&reset, "key")?;
            state.remove_index(key)?;
            state.latest.shift_remove(key);
        } else {
            let mut row = wire::parse("binding", &raw).map_err(|_| {
                StoreError::diagnostic(
                    "STORE_CORRUPT",
                    wire::diagnostics("binding", &raw, false),
                    None,
                )
            })?;
            let key = string(&row, "key")?.to_owned();
            let peer = key.ends_with(&format!(":peer:{}", string(&row, "sessionId")?));
            if row.get("kind").is_none() {
                row["kind"] = if peer { "peer" } else { "primary" }.into();
            }
            require((row["kind"] != "peer" || peer) && row.get("resident").is_none())?;
            state.remove_index(&key)?;
            state
                .keys_by_session
                .entry(string(&row, "sessionId")?.to_owned())
                .or_default()
                .insert(key.clone());
            state.latest.insert(key, row);
        }
        Ok(())
    }
}

struct Resident {
    state: Value,
    mutations: super::seen_ids::SeenIds,
    pins: IndexSet<String>,
}
impl Default for Resident {
    fn default() -> Self {
        Self {
            state: json!({"schemaVersion":1,"revision":0,"desired":"disabled","incarnation":0,
                "retainedSessionIds":[],"updatedAt":"1970-01-01T00:00:00.000Z"}),
            mutations: Default::default(),
            pins: Default::default(),
        }
    }
}
struct ResidentFold;
impl JournalFold for ResidentFold {
    type State = Resident;
    fn fold(&self, state: &mut Resident, line: &str, _: usize) -> Result<()> {
        if line.is_empty() {
            return Ok(());
        }
        let mut row = wire::parse("resident", &*crate::jsjson::document(line)?)?;
        let next = row["state"].take();
        let expected = number(&state.state, "revision");
        require(
            number(&row, "revision") == expected + 1
                && row["revision"] == next["revision"]
                && state.mutations.insert(string(&row, "mutationId")?)?
                && row["requestHash"]
                    == wire::digest(wire::stringify(&json!({"expected":expected,"next":next}))?),
        )?;
        validate_advance(&state.state, &next)?;
        let transition = &next["transition"];
        for id in list(&next, "retainedSessionIds")
            .iter()
            .chain([
                &next["activeBinding"]["sessionId"],
                &transition["predecessor"]["sessionId"],
                &transition["successor"]["sessionId"],
            ])
            .filter_map(Value::as_str)
        {
            state.pins.insert(id.to_owned());
        }
        state.state = next;
        Ok(())
    }
}

fn validate_advance(previous: &Value, next: &Value) -> Result<()> {
    let old = number(previous, "incarnation");
    let new = number(next, "incarnation");
    let old_binding = &previous["activeBinding"];
    let binding = &next["activeBinding"];
    let transition = &next["transition"];
    require(
        new >= old
            && (next["desired"] != "enabled" || next.get("selection").is_some())
            && binding.is_null() == next["activeGeneration"].is_null(),
    )?;
    for t in next
        .get("transition")
        .into_iter()
        .chain(list(next, "successionHistory"))
    {
        require(
            (t["predecessor"].is_null()
                || t["predecessor"]["incarnation"] == t["expectedIncarnation"])
                && (t["successor"].is_null()
                    || number(&t["successor"], "incarnation") > number(t, "expectedIncarnation")),
        )?;
    }
    for receipt in list(next, "continuityReceipts") {
        if let Some(adoption) = receipt.get("adoption") {
            let ids = list(adoption, "handledSourceIds");
            let account = string(adoption, "account")?;
            require(
                crate::jsjson::node_utf8(account).len() <= 32768
                    && !wire::trim(account).is_empty()
                    && ids
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<HashSet<_>>()
                        .len()
                        == ids.len(),
            )?;
        }
    }
    require(
        transition.is_null()
            || next["incarnation"] == transition["expectedIncarnation"]
            || next["incarnation"] == transition["successor"]["incarnation"],
    )?;
    if binding.is_null() {
        return Ok(());
    }
    require(
        binding["kind"] == "resident"
            && binding["key"] == RESIDENT
            && binding["scope"]["kind"] == "fleet"
            && binding["resident"]["incarnation"] == next["incarnation"]
            && binding["grant"]["subjectSessionId"] == binding["sessionId"]
            && binding["grant"]["scope"]["kind"] == "fleet",
    )?;
    for identity in [&transition["predecessor"], &transition["successor"]] {
        require(
            identity["incarnation"] != next["incarnation"]
                || identity["sessionId"] == binding["sessionId"]
                    && identity["generation"] == next["activeGeneration"],
        )?;
    }
    if binding["sessionId"] != old_binding["sessionId"] || old != new {
        require(next["desired"] == "enabled" && new == old + 1)?;
        if old > 0 {
            require(
                transition["phase"] == "committed"
                    && transition["expectedIncarnation"] == old
                    && transition["predecessor"]["incarnation"] == old
                    && (old_binding.is_null()
                        || transition["predecessor"]["sessionId"] == old_binding["sessionId"])
                    && transition["successor"]["sessionId"] == binding["sessionId"]
                    && transition["successor"]["incarnation"] == new
                    && !next["latestPacket"].is_null()
                    && transition["packet"] == next["latestPacket"],
            )?;
        }
    }
    Ok(())
}

pub struct OrchestratorStore {
    ordinary: ValidatedJournal<Ordinary>,
    resident: ValidatedJournal<ResidentFold>,
}
impl OrchestratorStore {
    pub fn new(state: &Path) -> Self {
        let dir = state.join("orchestration");
        Self {
            ordinary: ValidatedJournal::new(dir.join("bindings.jsonl"), Ordinary),
            resident: ValidatedJournal::new(dir.join("strigoi/records.jsonl"), ResidentFold),
        }
    }
    fn select_resident<T>(&mut self, select: impl FnOnce(&Resident) -> T) -> Result<T> {
        let (active, value) = self
            .resident
            .read_selected(|s| {
                (
                    s.state["activeBinding"]["sessionId"]
                        .as_str()
                        .map(str::to_owned),
                    select(s),
                )
            })
            .map_err(|e| {
                StoreError::diagnostic(
                    "STRIGOI_CORRUPT_STATE",
                    match e {
                        StoreError::Invalid(_) | StoreError::Json(_) => "Invalid resident journal",
                        _ => "Resident journal unavailable or invalid",
                    },
                    None,
                )
            })?;
        self.ordinary.read_selected(|b| {
            if b.legacy_resident {
                return Err(StoreError::diagnostic(
                    "STRIGOI_CORRUPT_STATE",
                    "Resident record in legacy binding journal",
                    None,
                ));
            }
            if let Some(id) = &active
                && b.keys_by_session.contains_key(id)
            {
                return Err(StoreError::diagnostic(
                    "STRIGOI_SESSION_CONFLICT",
                    "Resident session conflicts with ordinary binding",
                    None,
                ));
            }
            Ok(value)
        })?
    }
    fn resident(&mut self) -> Result<Option<Value>> {
        self.select_resident(|s| s.state.get("activeBinding").cloned())
    }
    pub fn resident_state(&mut self) -> Result<Value> {
        self.select_resident(|s| s.state.clone())
    }
    pub fn retention_pins(&mut self) -> Result<IndexSet<String>> {
        self.select_resident(|s| s.pins.clone())
    }
    pub fn list(&mut self) -> Result<Vec<Value>> {
        let mut rows: Vec<_> = self
            .ordinary
            .read_selected(|b| b.latest.values().cloned().collect())?;
        match self.resident() {
            Ok(Some(r)) => rows.push(r),
            Ok(None)
            | Err(StoreError::Diagnostic {
                code: "STRIGOI_CORRUPT_STATE",
                ..
            }) => {}
            Err(StoreError::Diagnostic {
                code: "STRIGOI_SESSION_CONFLICT",
                ..
            }) => {
                let id = self
                    .resident
                    .read_selected(|s| s.state["activeBinding"]["sessionId"].clone())?;
                rows.retain(|row| row["sessionId"] != id);
            }
            Err(other) => return Err(other),
        }
        Ok(rows)
    }
    fn checked(&mut self, ordinary: Value) -> Result<Option<Value>> {
        match self.resident() {
            Ok(_)
            | Err(StoreError::Diagnostic {
                code: "STRIGOI_CORRUPT_STATE",
                ..
            }) => {}
            Err(StoreError::Diagnostic {
                code: "STRIGOI_SESSION_CONFLICT",
                ..
            }) if self.resident.read_selected(|s| {
                s.state["activeBinding"]["sessionId"] != ordinary["sessionId"]
            })? => {}
            Err(e) => return Err(e),
        }
        Ok(Some(ordinary))
    }
    pub fn get(&mut self, key: &str) -> Result<Option<Value>> {
        if key == RESIDENT {
            return self.resident();
        }
        match self
            .ordinary
            .read_selected(|b| b.latest.get(key).cloned())?
        {
            Some(row) => self.checked(row),
            None => Ok(None),
        }
    }
    pub fn find_by_session_id(&mut self, id: &str) -> Result<Option<Value>> {
        match self.ordinary.read_selected(|b| b.find(id).cloned())? {
            Some(row) => self.checked(row),
            None => Ok(self.resident()?.filter(|r| r["sessionId"] == id)),
        }
    }
}
