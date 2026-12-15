use super::*;
use crate::{
    jsjson,
    store::{FleetDetachStore, FleetPreferenceStore, SessionStore},
};
use parking_lot::Mutex;
use std::cmp::Ordering;
use time::OffsetDateTime;

pub const WRITE_METHODS: &[&str] = &[
    "session.rename",
    "session.togglePin",
    "session.project.set",
    "session.reorder",
    "session.delete",
    "fleet.preference.set",
    "fleet.folderDisposition.set",
    "fleet.visit.set",
    "fleet.nvimLayout.set",
];

pub(super) fn now() -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    OffsetDateTime::now_utc().format(fmt).expect("UTC format")
}

pub(super) struct Writers {
    catalog: Mutex<SessionStore>,
    preferences: Mutex<FleetPreferenceStore>,
    detaches: Mutex<FleetDetachStore>,
    latest: Mutex<Option<(u64, Arc<Sessions>)>>,
}

impl Writers {
    pub fn new(catalog: SessionStore) -> Self {
        let root = catalog.state_dir();
        Self {
            preferences: Mutex::new(FleetPreferenceStore::new(root)),
            detaches: Mutex::new(FleetDetachStore::new(root)),
            catalog: Mutex::new(catalog),
            latest: Mutex::default(),
        }
    }

    // P2-MERGE(p2-replay): use the integrated generation-aware Sessions
    // accessor here when available. The Phase 1 Sessions object is immutable.
    pub fn current(&self, initial: &Arc<Sessions>) -> Result<Arc<Sessions>, RpcError> {
        let mut latest = self.latest.lock();
        let generation = initial.shared.generation(Cache::Catalog);
        if generation == 0 {
            return Ok(initial.clone());
        }
        if let Some((at, current)) = &*latest
            && *at == generation
        {
            return Ok(current.clone());
        }
        let current = Arc::new(Sessions::from_shared(initial.shared.clone()).map_err(store_error)?);
        *latest = Some((generation, current.clone()));
        Ok(current)
    }

    pub fn dispatch(
        &self,
        model: &Model,
        method: &str,
        raw: &(impl RequestParams + ?Sized),
    ) -> MethodResult {
        let p = write_params::parse(method, raw)?;
        if method == "fleet.reattach" {
            return self.reattach(&model.current()?, text(&p["detachIdentity"]));
        }
        if method.starts_with("fleet.") {
            let mut store = self.preferences.lock();
            match method {
                "fleet.preference.set" => store.set(text(&p["cwd"]), &p["profile"]),
                "fleet.folderDisposition.set" => {
                    store.set_folder_disposition(text(&p["key"]), &p["disposition"])
                }
                "fleet.nvimLayout.set" => store.set_nvim_layout(p["enabled"] == true),
                "fleet.visit.set" => store.set_visit_preferences(&p),
                _ => unreachable!(),
            }
            .map_err(store_error)?;
            return Ok(json!({"saved":true}));
        }

        // Lock before resolving the current record. Two concurrent toggles
        // must never both calculate their new value from the same observation.
        let mut store = self.catalog.lock();
        let current = model.current()?;
        let id = text(&p["sessionId"]);
        let mut record = current.session(id)?.clone();
        match method {
            "session.rename" => {
                let name = text(&p["name"])
                    .split(write_params::space)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                record["name"] = jsjson::utf16_slice(&name, 0, Some(120)).into();
            }
            "session.togglePin" => record["pinned"] = (record["pinned"] != true).into(),
            "session.project.set" => record["projectRoot"] = p["projectRoot"].clone(),
            "session.reorder" => {
                return reorder(&current, &mut store, &record, p["direction"] == "up");
            }
            "session.delete" => return retirement::delete(&current, &mut store, &record),
            _ => unreachable!(),
        }
        persist(&current, &mut store, &mut record)?;
        Ok(record)
    }

    fn reattach(&self, model: &Model, identity: &str) -> MethodResult {
        let store = self.detaches.lock();
        let Some(id) = store.latest_session_id(identity).map_err(store_error)? else {
            return Ok(json!({"status":"none"}));
        };
        if let Some(record) = model.sessions.record(&id) {
            let active = record["executionState"] == "active";
            if active
                || !record["exitCode"].is_null()
                    && matches!(text(&record["attentionState"]), "interrupted" | "done")
            {
                return Ok(json!({"status":"ready","record":record,"requiresResume":!active}));
            }
        }
        // Never re-read the latest id when constructing the conditional clear.
        store.clear(identity, &id).map_err(store_error)?;
        Ok(json!({"status":"stale"}))
    }
}

pub(super) fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

pub(super) fn persist(
    model: &Model,
    store: &mut SessionStore,
    record: &mut Value,
) -> Result<(), RpcError> {
    record["updatedAt"] = now().into();
    store.put(record).map_err(store_error)?;
    model.sessions.shared.invalidate(Cache::Catalog);
    Ok(())
}

fn compare(a: &Value, b: &Value) -> Ordering {
    if a.get("pinned") != b.get("pinned") {
        return if a["pinned"] == true {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let order = |r: &Value| {
        r["displayOrder"]
            .as_u64()
            .unwrap_or(jsjson::MAX_SAFE_INTEGER)
    };
    fn updated(r: &Value) -> &str {
        text(r.get("meaningfulUpdatedAt").unwrap_or(&r["updatedAt"]))
    }
    order(a)
        .cmp(&order(b))
        .then_with(|| jsjson::locale_compare(updated(b), updated(a)))
}

fn reorder(model: &Model, store: &mut SessionStore, record: &Value, up: bool) -> MethodResult {
    let Value::Array(mut group) = model.sessions.list() else {
        unreachable!()
    };
    group.retain(|r| r["cwd"] == record["cwd"] && r.get("kind") == record.get("kind"));
    // TS compares explicit false with missing as greater in *both* directions.
    // Use stable binary insertion for these mixed legacy groups, matching
    // V8's short-array comparisons without requiring a total order.
    if group.iter().any(|r| r["pinned"] == false) && group.iter().any(|r| r.get("pinned").is_none())
    {
        for i in 1..group.len() {
            let at =
                group[..i].partition_point(|other| compare(&group[i], other) != Ordering::Less);
            group[at..=i].rotate_right(1);
        }
    } else {
        group.sort_by(compare);
    }
    if let Some(i) = group.iter().position(|r| r["id"] == record["id"])
        && let Some(target) = i.checked_add_signed(if up { -1 } else { 1 })
        && target < group.len()
    {
        group.swap(i, target);
        for (order, r) in group.iter_mut().enumerate() {
            r["displayOrder"] = order.into();
            persist(model, store, r)?;
        }
    }
    Ok(Value::Array(group))
}
