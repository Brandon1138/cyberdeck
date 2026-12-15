use super::{
    JournalFold, Result, StoreError, ValidatedJournal, number, replay, require, string, wire,
};
use crate::jsjson;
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
        let row = parse_fleet(&row)?;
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

pub struct FleetDetachStore {
    path: std::path::PathBuf,
    // TS chains detach writes on success only, unlike ValidatedJournal.
    // Once an append fails, a subsequent call must surface that failure.
    tail: parking_lot::Mutex<Option<(&'static str, String)>>,
}
impl FleetDetachStore {
    pub fn new(state: &Path) -> Self {
        Self {
            path: state.join("ui/fleet-detaches.jsonl"),
            tail: Default::default(),
        }
    }
    pub fn load(&self) -> Result<IndexMap<String, String>> {
        let mut latest = IndexMap::new();
        replay(&self.path, true, |raw| {
            let row = parse_detach(&raw)?;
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
        require((1..=200).contains(&codepoints(key)))?;
        Ok(self.load()?.shift_remove(key))
    }
    pub fn append(&self, entry: &Value) -> Result<()> {
        let row = parse_detach(entry)?;
        let mut tail = self.tail.lock();
        if let Some((code, message)) = tail.as_ref() {
            return Err(StoreError::diagnostic(code, message, None));
        }
        let result = append_fleet(&self.path, &row);
        if let Err(e) = &result {
            *tail = Some((e.code(), e.to_string()))
        }
        result
    }
}

fn envelope(kind: &str) -> Value {
    json!({"recordType":kind,"eventId":uuid::Uuid::new_v4().to_string(),
        "persistedAt":super::sessions::timestamp()})
}

impl FleetPreferenceStore {
    fn append(&mut self, row: Value) -> Result<()> {
        // TS appends without a repair token or implicit read, even when
        // earlier preferences are malformed. Only replay interprets aliases.
        append_fleet(self.0.path(), &parse_fleet(&row)?)
    }
    pub fn set(&mut self, cwd: &str, profile: &Value) -> Result<()> {
        let mut row = envelope("fleet.launch-profile");
        row["cwd"] = cwd.into();
        row["profile"] = profile.clone();
        self.append(row)
    }
    pub fn set_folder_disposition(&mut self, key: &str, disposition: &Value) -> Result<()> {
        let mut row = envelope("fleet.folder-collapse");
        row["key"] = key.into();
        row["disposition"] = disposition.clone();
        self.append(row)
    }
    pub fn set_nvim_layout(&mut self, enabled: bool) -> Result<()> {
        let mut row = envelope("fleet.nvim-layout");
        row["key"] = "/@nvim-layout".into();
        row["enabled"] = enabled.into();
        self.append(row)
    }
    pub fn set_visit_preferences(&mut self, preferences: &Value) -> Result<()> {
        let mut row = envelope("fleet.visit");
        row["preferences"] = preferences.clone();
        if row["preferences"]["view"] == "workers" {
            row["preferences"]["view"] = "live".into();
        }
        self.append(row)
    }
    pub fn set_project(&mut self, root: &str, registered: bool) -> Result<()> {
        let mut row = envelope("fleet.project");
        row["root"] = root.into();
        row["registered"] = registered.into();
        self.append(row)
    }
    pub fn complete_project_migration(&mut self) -> Result<()> {
        let mut row = envelope("fleet.project-migration");
        row["key"] = "/@project-migration".into();
        self.append(row)
    }
}

impl FleetDetachStore {
    fn write_target(&self, kind: &str, identity: &str, id: &str) -> Result<()> {
        let mut row = envelope(kind);
        row["identity"] = identity.into();
        row["sessionId"] = id.into();
        self.append(&row)
    }
    pub fn record(&self, identity: &str, id: &str) -> Result<()> {
        self.write_target("fleet.detach", identity, id)
    }
    pub fn clear(&self, identity: &str, observed_id: &str) -> Result<()> {
        self.write_target("fleet.detach.clear", identity, observed_id)
    }
}

// These are unconditional appends. Preserve the failing operation before
// returning through the RPC boundary. Handle operations have no path in Node.
fn append_fleet(path: &Path, row: &Value) -> Result<()> {
    use std::io::Write;
    let bytes = wire::line(row)?;
    let mut file = super::files::open_private_append_file(path)
        .map_err(|e| fleet_error(e, "open", Some(path)))?;
    file.write_all(&bytes)
        .map_err(|e| fleet_error(e.into(), "write", None))?;
    file.sync_all()
        .map_err(|e| fleet_error(e.into(), "fsync", None))?;
    super::files::close(file).map_err(|e| fleet_error(e, "close", None))
}

fn fleet_error(err: StoreError, operation: &str, path: Option<&Path>) -> StoreError {
    let StoreError::Io(ref io) = err else {
        return err;
    };
    let (code, reason) = match io.raw_os_error() {
        Some(libc::EISDIR) => ("EISDIR", "illegal operation on a directory"),
        Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
        Some(libc::EEXIST) => ("EEXIST", "file already exists"),
        Some(libc::ENOENT) => ("ENOENT", "no such file or directory"),
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::EPERM) => ("EPERM", "operation not permitted"),
        Some(libc::EROFS) => ("EROFS", "read-only file system"),
        Some(libc::ENOSPC) => ("ENOSPC", "no space left on device"),
        Some(libc::EIO) => ("EIO", "i/o error"),
        Some(libc::EMFILE) => ("EMFILE", "too many open files"),
        Some(libc::ELOOP) => ("ELOOP", "too many symbolic links encountered"),
        Some(libc::EFBIG) => ("EFBIG", "file too large"),
        Some(libc::ENAMETOOLONG) => ("ENAMETOOLONG", "name too long"),
        _ => return err,
    };
    let (operation, path) = if code == "EEXIST" && operation == "open" {
        ("mkdir", path.and_then(Path::parent))
    } else {
        (operation, path)
    };
    let suffix = path.map_or_else(String::new, |p| format!(" '{}'", p.display()));
    StoreError::diagnostic(code, format!("{code}: {reason}, {operation}{suffix}"), None)
}

fn codepoints(s: &str) -> usize {
    char::decode_utf16(jsjson::utf16_units(s)).count()
}

// Zod 4 counts code points, whereas the shared schema reader currently
// counts UTF-16 units. Check these bounds separately only when the ordinary
// parse fails. Keep using the reader for object shape, order and all other
// fields. Restore the original text at the same position after validation.
fn parse_detach(row: &Value) -> Result<Value> {
    let parsed = wire::parse("detach", row);
    if parsed.is_ok() {
        return parsed;
    }
    let identity = wire::trim(string(row, "identity")?);
    require(jsjson::utf16_len(identity) > 200 && codepoints(identity) <= 200)?;
    let mut bounded = jsjson::Document(jsjson::clone_value(row));
    bounded["identity"] = "x".into();
    let mut parsed = wire::parse("detach", &bounded)?;
    parsed["identity"] = identity.into();
    Ok(parsed)
}

fn parse_fleet(row: &Value) -> Result<Value> {
    let parsed = wire::parse("fleet", row);
    if parsed.is_ok() || row["recordType"] != "fleet.visit" {
        return parsed;
    }
    let mut bounded = jsjson::Document(jsjson::clone_value(row));
    let mut checked = vec![];
    for (group, key, max) in [
        ("replies", "seen", 600),
        ("replies", "latest", 600),
        ("lifecycle", "occurredAt", 64),
    ] {
        let Some(items) = bounded
            .get_mut("preferences")
            .and_then(|v| v.get_mut(group))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        for (id, item) in items {
            if id == "__proto__" {
                continue;
            }
            let field = if group == "lifecycle" {
                item.get_mut("notice").and_then(|v| v.get_mut(key))
            } else {
                item.get_mut(key)
            };
            if let Some(field) = field
                && let Some(s) = field.as_str()
                && jsjson::utf16_len(s) > max
            {
                require(codepoints(s) <= max)?;
                checked.push((
                    group,
                    id.clone(),
                    key,
                    std::mem::replace(field, Value::from("")),
                ));
            }
        }
    }
    let mut result = wire::parse("fleet", &bounded)?;
    for (group, id, key, original) in checked {
        let item = &mut result["preferences"][group][&id];
        if group == "lifecycle" {
            item["notice"][key] = original
        } else {
            item[key] = original
        }
    }
    Ok(result)
}
