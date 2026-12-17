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
    pub(super) catalog: Mutex<SessionStore>,
    pub(super) core: std::sync::OnceLock<std::sync::Weak<core::SessionCore>>,
    preferences: Mutex<FleetPreferenceStore>,
    detaches: Mutex<FleetDetachStore>,
    pub(super) feed: Option<Arc<crate::methods::notify::Feed>>,
    pub(super) execution: retirement::ExecutionWriter,
    pub(super) evidence: crate::store::strigoi::StrigoiStore,
}

impl Writers {
    pub fn new(catalog: SessionStore, feed: Option<Arc<crate::methods::notify::Feed>>) -> Self {
        let root = catalog.state_dir();
        Self {
            preferences: Mutex::new(FleetPreferenceStore::new(root)),
            detaches: Mutex::new(FleetDetachStore::new(root)),
            evidence: crate::store::strigoi::StrigoiStore::new(root),
            catalog: Mutex::new(catalog),
            core: Default::default(),
            feed,
            execution: Default::default(),
        }
    }

    pub(super) fn live(&self) -> Option<Arc<core::SessionCore>> {
        self.core.get()?.upgrade()
    }
    pub fn dispatch(
        &self,
        model: &Model,
        method: &str,
        raw: &(impl RequestParams + ?Sized),
    ) -> MethodResult {
        let p = write_params::parse(method, raw)?;
        if method == "fleet.reattach" {
            return self.reattach(model, text(&p["detachIdentity"]));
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
        let id = text(&p["sessionId"]);
        let mut record = (*model.session(id)?).clone();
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
                return reorder(model, &mut store, &record, p["direction"] == "up");
            }
            "session.delete" => return retirement::delete(model, &mut store, &record),
            _ => unreachable!(),
        }
        persist(model, &mut store, &mut record, None)?;
        Ok(record)
    }

    fn reattach(&self, model: &Model, identity: &str) -> MethodResult {
        let store = self.detaches.lock();
        let Some(id) = store.latest_session_id(identity).map_err(store_error)? else {
            return Ok(json!({"status":"none"}));
        };
        if let Some(core) = self.live() {
            let target = core.resolve_reattach_target(&id);
            if target["status"] == "stale" {
                store.clear(identity, &id).map_err(store_error)?;
            }
            return Ok(target);
        }
        if let Some(record) = model.sessions.record_arc(&id).map_err(store_error)? {
            let active = record["executionState"] == "active";
            if active
                || !record["exitCode"].is_null()
                    && matches!(text(&record["attentionState"]), "interrupted" | "done")
            {
                return Ok(json!({"status":"ready","record":*record,"requiresResume":!active}));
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
    unlink: Option<&str>,
) -> Result<(), RpcError> {
    let live = model.writers.as_ref().and_then(|w| w.live());
    record["updatedAt"] = now().into();
    store.put(record).map_err(store_error)?;
    model
        .sessions
        .shared
        .committed_record(text(&record["id"]), Some(record));
    if let Some(live) = live {
        live.operator_edit(record, unlink)
    }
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
    let Value::Array(mut group) = model.sessions.list().map_err(store_error)? else {
        unreachable!()
    };
    group.retain(|r| r["cwd"] == record["cwd"] && r.get("kind") == record.get("kind"));
    // TS compares explicit false with missing as greater in *both* directions.
    // Reproduce V8 run detection, binary insertion and merges for these groups.
    if group.iter().any(|r| r["pinned"] == false) && group.iter().any(|r| r.get("pinned").is_none())
    {
        super::display_order::sort(&mut group, |a, b| compare(a, b) == Ordering::Less);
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
            persist(model, store, r, None)?;
        }
    }
    Ok(Value::Array(group))
}

#[test]
fn legacy_pin_runs_match_ts_digest() {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    let mut state = 7u32;
    let mut random = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state
    };
    for _ in 0..256 {
        let n = 2 + random() % 500;
        let mut group: Vec<_> = (0..n)
            .map(|index| {
                let k = random() % (n * 3);
                let mut row =
                    json!({"index":index,"displayOrder":k,"updatedAt":"2099-01-01T00:00:00.000Z"});
                if k % 3 != 0 {
                    row["pinned"] = (k % 3 == 2).into();
                }
                row
            })
            .collect();
        super::display_order::sort(&mut group, |a, b| compare(a, b) == Ordering::Less);
        let order: Vec<_> = group.iter().map(|r| &r["index"]).collect();
        digest.update(jsjson::to_vec(&order).unwrap());
        digest.update(b"\n");
    }
    assert_eq!(
        hex::encode(digest.finalize()),
        include_str!("../../../tests/oracles/p2-fleet/display-order.sha256").trim()
    );
}
