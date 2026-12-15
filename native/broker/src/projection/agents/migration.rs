//! In-memory equivalents of the startup migration and session liveness pass.
//! The observable lease fields are enough. Never mint a lease or credentials.
use super::actors::controller;
use super::*;
use store::coordination::{LegacyWorkerCoordination, migrate_legacy_worker_sessions};

struct Migration<'a> {
    bindings: &'a mut OrchestratorStore,
    subjects: &'a mut Rows,
    at: i64,
}

impl LegacyWorkerCoordination for Migration<'_> {
    fn get_subject(&self, id: &str) -> Option<&Value> {
        self.subjects.get(id)
    }
    fn resolve_stable_controller(
        &mut self,
        parent: &str,
        _: &Value,
    ) -> store::Result<Option<Value>> {
        Ok(self
            .bindings
            .find_by_session_id(parent)?
            .map(|b| json!({"controllerId":controller(&b)})))
    }
    fn register_subject(&mut self, input: Value) -> store::Result<Value> {
        let id = text(&input["subjectId"]);
        let mut subject = select(
            &input,
            &[
                "subjectId",
                "subjectKind",
                "origin",
                "lifecycle",
                "resources",
            ],
        );
        subject["lease"] = if let Some(owner) = input.get("controller") {
            json!({"controller":owner,"state":"active","expiresAt":iso(self.at+30_000)})
        } else {
            json!({"state":"orphaned","expiresAt":iso(self.at)})
        };
        let orphaned = subject["lease"]["state"] == "orphaned";
        self.subjects.insert(id.to_owned(), subject);
        Ok(json!({"outcomes":[{"code":if orphaned{"ORPHANED"}else{"ACQUIRED"}}]}))
    }
}

pub(super) fn recover(
    model: &Agents,
    subjects: &mut Rows,
    live: &mut HashMap<String, Value>,
) -> Result<()> {
    let catalog = model.catalog()?;
    let legacy = &model.recovered()?.legacy;
    let mut store = model.shared.bindings.lock();
    let at = model.started;
    migrate_legacy_worker_sessions(
        legacy,
        &mut Migration {
            bindings: &mut store,
            subjects,
            at,
        },
    )
    .map_err(store_error)?;
    let bindings = store.list().map_err(store_error)?;
    drop(store);
    let mut controllers: HashMap<_, _> = bindings
        .iter()
        .map(|b| (controller(b), text(&b["sessionId"])))
        .collect();
    // Disappeared bindings revoke prior session observations too.
    let mut removed = Vec::new();
    for (cid, observation) in live.iter() {
        if !controllers.contains_key(cid)
            && let Some(id) = observation["session"]["sessionId"].as_str()
        {
            removed.push((cid.clone(), id.to_owned()));
        }
    }
    for (cid, id) in &removed {
        controllers.insert(cid.clone(), id);
    }
    let mut expired = HashMap::new();
    for (cid, id) in controllers {
        let previous = live.get(&cid).unwrap_or(&Value::Null);
        let generation = catalog
            .get(id)
            .and_then(|r| r["generation"].as_u64())
            .or_else(|| previous["session"]["generation"].as_u64())
            .unwrap_or(1);
        let session = json!({"sessionId":id,"generation":generation});
        if previous["state"] == "disconnected" && previous["session"] == session {
            continue;
        }
        // A later generation cannot reset an old, already elapsed deadline.
        if previous.get("session").is_some() && previous["state"] == "disconnected" {
            let deadline = millis(&previous["observedAt"]) + 15_000;
            if at >= deadline {
                expired.insert(cid.clone(), deadline);
            }
        }
        live.insert(
            cid,
            json!({"state":"disconnected","session":session,"observedAt":iso(at)}),
        );
    }
    for s in subjects.values_mut() {
        let lease = &mut s["lease"];
        if matches!(text(&lease["state"]), "active" | "contested")
            && let Some(&deadline) = expired.get(text(&lease["controller"]["controllerId"]))
        {
            lease["state"] = json!("orphaned");
            lease["expiresAt"] = json!(iso(deadline));
        }
    }
    Ok(())
}
