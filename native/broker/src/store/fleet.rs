use super::{
    JournalFold, Result, StoreError, ValidatedJournal, number, replay, require, string, wire,
};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Clone, Serialize, Debug)]
pub struct FleetPreferences {
    pub projects: IndexMap<String, bool>,
    pub profiles: IndexMap<String, Value>,
    pub folders: IndexMap<String, Value>,
    pub enabled: bool,
    pub migrated: bool,
    pub visit: Value,
}
impl Default for FleetPreferences {
    fn default() -> Self {
        Self {
            projects: IndexMap::new(),
            profiles: IndexMap::new(),
            folders: IndexMap::new(),
            enabled: true,
            migrated: false,
            visit: json!({"replies":{},"lifecycle":{}}),
        }
    }
}
impl FleetPreferences {
    pub fn list_projects(&self) -> Vec<&str> {
        let mut projects: Vec<_> = self
            .projects
            .iter()
            .filter(|(_, reg)| **reg)
            .map(|(root, _)| root.as_str())
            .collect();
        projects.sort_by(|a, b| crate::jsjson::locale_compare(a, b));
        projects
    }
    fn apply(&mut self, mut row: crate::jsjson::Document) -> Result<()> {
        if row["recordType"] == "fleet.visit"
            && let Some(map) = row.get_mut("preferences").and_then(Value::as_object_mut)
        {
            match map.get("view").and_then(Value::as_str) {
                Some("attention" | "runtime" | "projects") => {
                    map.shift_remove("view");
                }
                Some("workers") => {
                    map.insert("view".into(), "live".into());
                }
                _ => {}
            }
        }
        let row = wire::parse("fleet", &row)?;
        match string(&row, "recordType")? {
            "fleet.project" => {
                self.projects
                    .insert(string(&row, "root")?.into(), row["registered"] == true);
            }
            "fleet.launch-profile" => {
                self.profiles
                    .insert(string(&row, "cwd")?.into(), row["profile"].clone());
            }
            "fleet.folder-collapse" => {
                self.folders
                    .insert(string(&row, "key")?.into(), row["disposition"].clone());
            }
            "fleet.nvim-layout" => self.enabled = row["enabled"] == true,
            "fleet.project-migration" => self.migrated = true,
            "fleet.visit" => {
                let prefs = &row["preferences"];
                if !prefs["view"].is_null() {
                    self.visit["view"] = prefs["view"].clone();
                }
                if prefs["lifecycleInitialized"] == true {
                    self.visit["lifecycleInitialized"] = true.into();
                }
                for key in ["lifecycle", "replies"] {
                    if let Some(rows) = prefs[key].as_object() {
                        for (id, new) in rows {
                            let old = &self.visit[key][id];
                            self.visit[key][id] = if key == "lifecycle" {
                                lifecycle(old, new)
                            } else {
                                reply(old, new)
                            };
                        }
                    }
                }
            }
            _ => return Err(super::corrupt()),
        }
        Ok(())
    }
}
fn lifecycle(old: &Value, new: &Value) -> Value {
    let max = |k| number(old, k).max(number(new, k));
    let ack = max("acknowledgedGeneration");
    let mut row = json!({"generation":max("generation"),"acknowledgedGeneration":ack,"baselineGeneration":max("baselineGeneration")});
    let notice = if number(&old["notice"], "generation") >= number(&new["notice"], "generation") {
        &old["notice"]
    } else {
        &new["notice"]
    };
    let prior = number(old, "generation");
    let next = number(new, "generation");
    let chosen = if prior > next || prior == next && old["presence"] == "absent" {
        old
    } else {
        new
    };
    if let Some(p) = chosen.get("presence") {
        row["presence"] = p.clone();
    }
    if number(notice, "generation") > ack {
        row["notice"] = notice.clone();
    }
    row
}
fn reply(old: &Value, new: &Value) -> Value {
    let order = |r: &Value| (number(r, "generation"), number(r, "canonicalTurns"));
    let seen = |r: &Value| {
        let same = r["seen"] == r["latest"];
        let get = |key, fallback| {
            crate::jsjson::js_number_to_index(&r[key])
                .unwrap_or_else(|| if same { number(r, fallback) } else { 0 })
        };
        (
            get("seenGeneration", "generation"),
            get("seenCanonicalTurns", "canonicalTurns"),
        )
    };
    let mut latest = if order(old) > order(new) { old } else { new }.clone();
    let read = if seen(old) > seen(new) { old } else { new };
    latest["seen"] = read["seen"].clone();
    let (generation, turns) = seen(read);
    if !old.is_null() || read.get("seenCanonicalTurns").is_some() {
        latest["seenCanonicalTurns"] = turns.into();
    }
    if generation > 0 {
        latest["seenGeneration"] = generation.into();
    }
    latest
}
struct PreferencesFold;
impl JournalFold for PreferencesFold {
    type State = FleetPreferences;
    fn fold(&self, state: &mut FleetPreferences, line: &str, n: usize) -> Result<()> {
        if wire::trim(line).is_empty() {
            return Ok(());
        }
        crate::jsjson::document(line)
            .map_err(StoreError::from)
            .and_then(|row| state.apply(row))
            .map_err(|_| StoreError::Record {
                code: "Invalid Fleet preference",
                line: n,
            })
    }
}
pub struct FleetPreferenceStore(ValidatedJournal<PreferencesFold>);
impl FleetPreferenceStore {
    pub fn new(state: &Path) -> Self {
        Self(ValidatedJournal::new(
            state.join("ui/fleet-preferences.jsonl"),
            PreferencesFold,
        ))
    }
    pub fn load(&mut self) -> Result<FleetPreferences> {
        self.0.read()
    }
    pub fn select<T>(&mut self, f: impl FnOnce(&FleetPreferences) -> T) -> Result<T> {
        self.0.read_selected(f)
    }
}

pub struct FleetDetachStore(std::path::PathBuf);
impl FleetDetachStore {
    pub fn new(state: &Path) -> Self {
        Self(state.join("ui/fleet-detaches.jsonl"))
    }
    pub fn load(&self) -> Result<IndexMap<String, String>> {
        let mut latest = IndexMap::new();
        replay(&self.0, true, |raw| {
            let row = wire::parse("detach", &raw)?;
            let who = string(&row, "identity")?;
            let id = string(&row, "sessionId")?;
            if row["recordType"] == "fleet.detach" {
                latest.insert(who.to_owned(), id.to_owned());
            } else if latest.get(who).is_some_and(|s| s == id) {
                latest.shift_remove(who);
            }
            Ok(())
        })
        .map_err(|e| match e {
            StoreError::Record { line, .. } => StoreError::Record {
                code: "Invalid Fleet detach record",
                line,
            },
            other => other,
        })?;
        Ok(latest)
    }
    pub fn latest_session_id(&self, identity: &str) -> Result<Option<String>> {
        let key = wire::trim(identity);
        require((1..=200).contains(&crate::jsjson::utf16_len(key)))?;
        Ok(self.load()?.shift_remove(key))
    }
    pub fn append(&self, entry: &Value) -> Result<()> {
        super::append_synced(&self.0, &wire::parse("detach", entry)?)
    }
}
