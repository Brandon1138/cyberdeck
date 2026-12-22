use super::super::workflows::WorkflowStore;
use super::*;
use std::fs;

pub fn instruction_session_ids(r: &Value) -> Vec<String> {
    let mut ids = IndexSet::new();
    for field in ["actorSessionId", "targetSessionId", "senderSessionId"] {
        if let Some(id) = r[field].as_str() {
            ids.insert(id.to_owned());
        }
    }
    for continuation in list(r, "continuations") {
        for field in [
            "effectiveActorSessionId",
            "effectiveTargetSessionId",
            "effectiveSenderSessionId",
        ] {
            if let Some(id) = continuation[field].as_str() {
                ids.insert(id.to_owned());
            }
        }
    }
    ids.into_iter().collect()
}
fn valid_attention(wait: &Value) -> bool {
    let targets = list(&wait["statement"], "targets");
    let ids: HashSet<_> = targets
        .iter()
        .filter_map(|r| r["sessionId"].as_str())
        .collect();
    let authorities = list(wait, "authorities");
    let exact = |rows: &[Value]| {
        rows.len() == ids.len()
            && rows
                .iter()
                .filter_map(|r| r["sessionId"].as_str())
                .collect::<HashSet<_>>()
                == ids
    };
    let captured = list(&wait["coverage"], "captured");
    let receipts = list(wait, "receipts");
    if targets.len() != ids.len()
        || !exact(authorities)
        || !exact(captured)
        || receipts.iter().any(|r| {
            r["epoch"] != wait["epoch"] || number(r, "sequence") > number(wait, "readSequence")
        })
        || receipts
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect::<HashSet<_>>()
            .len()
            != receipts.len()
        || list(wait, "gaps")
            .iter()
            .any(|r| !ids.contains(r["sessionId"].as_str().unwrap_or_default()))
        || (wait.get("pendingIntent").is_some()
            && (wait["pendingIntent"]["epoch"] != wait["epoch"] || wait["status"] != "armed"))
        || (wait["status"] == "cancelled"
            && (wait["cancelledAt"].is_null() || wait["cancelReason"].is_null()))
    {
        return false;
    }
    let Some(coverage) = wait["coverage"].as_object() else {
        return false;
    };
    for rows in coverage
        .values()
        .chain(receipts.iter().map(|r| &r["coverage"]))
        .chain(
            ["decision", "pendingIntent", "consumption"]
                .iter()
                .filter_map(|k| wait[*k].get("coverage")),
        )
    {
        let Some(points) = rows.as_array() else {
            return false;
        };
        let mut seen = HashSet::new();
        for p in points {
            if !seen.insert(p["sessionId"].as_str())
                || !captured.iter().any(|head| {
                    head["sessionId"] == p["sessionId"]
                        && number(head, "eventOrdinal") >= number(p, "eventOrdinal")
                        && number(head, "completionTurn") >= number(p, "completionTurn")
                })
            {
                return false;
            }
        }
    }
    true
}
/// Revalidate sealed inventory with the same validators used by the live
/// stores. No packet text may confer worker or attention authority by itself.
pub(crate) fn sealed_record(attention: bool, value: &Value) -> Result<Value> {
    if attention {
        let wait = schema::parse("attention", value)?;
        if !valid_attention(&wait) {
            return Err(plain("STRIGOI_ATTENTION_SOURCE_INVALID"));
        }
        return Ok(wait);
    }
    // The ownership schema is nested under the coordination transaction.
    // Validate its existing row without constructing or publishing a journal.
    let mut row = wire::parse(
        "coordination",
        &json!({
            "schemaVersion":1, "recordType":"worker-coordination.transaction",
            "transactionId":"00000000-0000-0000-0000-000000000000",
            "persistedAt":value["updatedAt"], "subjects":[value]
        }),
    )?;
    Ok(row["subjects"][0].take())
}

pub(super) fn attention(root: &Path) -> Result<Vec<Value>> {
    let Some(entries) = files::optional(fs::read_dir(root.join("orchestration/attention-v1")))?
    else {
        return Ok(vec![]);
    };
    let mut names = Vec::new();
    for entry in entries {
        let name = entry?.path();
        if name.extension().is_some_and(|s| s == "json")
            && name
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| archive::digest_string(&json!(s)))
        {
            names.push(name)
        }
    }
    names.sort();
    let mut rows = Vec::new();
    for name in names {
        let Some(body) = files::optional(fs::read(&name))? else {
            continue;
        };
        let invalid = || {
            diagnostic(
                "ATTENTION_CORRUPT",
                format!(
                    "Invalid attention record at {}; recovery is held",
                    name.display()
                ),
            )
        };
        let raw = jsjson::document(&String::from_utf8_lossy(&body)).map_err(|_| invalid())?;
        let wait = schema::parse("attention", &raw).map_err(|_| invalid())?;
        let digest = wire::digest(jsjson::node_utf8(string(&wait, "controllerId")?).as_bytes());
        if !valid_attention(&wait) || name.file_stem().and_then(|p| p.to_str()) != Some(&digest) {
            return Err(invalid());
        }
        rows.push(wait)
    }
    Ok(rows)
}
impl StrigoiStore {
    pub fn relevant(&self, ids: &[String], controller: Option<&str>) -> Result<bool> {
        self.relevance(ids, controller, true)
    }
    pub(super) fn relevance(
        &self,
        ids: &[String],
        controller: Option<&str>,
        live: bool,
    ) -> Result<bool> {
        let residents = self.pins()?;
        if residents.is_empty() {
            return Ok(false);
        }
        let archived = self.has_source_pin(ids)?;
        if archived || ids.iter().any(|id| residents.contains(id)) {
            return Ok(true);
        }
        if self.read()?.get("activeBinding").is_none() {
            return Ok(false);
        }
        let controller = controller.ok_or_else(|| plain("AUTHORITY_UNAVAILABLE"))?;
        self.ownership(ids, controller, live)
    }
    /// Reuse validated resident, source and ownership views across mutations.
    pub(crate) fn for_writes(shared: &Arc<crate::projection::shared::Shared>) -> Arc<Self> {
        let catalog = Arc::downgrade(shared);
        let store = Self::new(&shared.ctx.state_dir).on_pins_changed(move || {
            if let Some(shared) = catalog.upgrade() {
                shared.invalidate(crate::projection::shared::Cache::Catalog);
            }
        });
        #[cfg(test)]
        let store = {
            let mut store = store;
            if let Some(env) = NEXT_WRITER_ENV.take() {
                store.env = env;
            }
            store
        };
        store.attach_relevance(shared);
        Arc::new(store)
    }

    /// Keep reference reservation, canonical publication and post-sync source
    /// capture under one authority. A corrupt resident isolates only that shard.
    pub(crate) fn publishing<T>(
        &self,
        ids: &[String],
        work: impl FnOnce(Option<&str>) -> Result<T>,
    ) -> Result<T> {
        self.with_authority(|| {
            let controller = if self.held() { None } else {
                self.isolate_corruption(|| {
                    let state = self.read()?;
                    Ok(state.get("activeBinding").map(|binding| {
                        crate::projection::coordination_authority::controller(binding)["controllerId"]
                            .as_str().expect("total controller identity").to_owned()
                    }))
                }, None)?
            };
            self.with_references(ids, controller.as_deref(), || work(controller.as_deref()))
        })
    }

    pub fn with_references<T>(
        &self,
        ids: &[String],
        controller: Option<&str>,
        commit: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.with_authority(|| {
            self.assert_retainable(ids)?;
            if !ids.is_empty()
                && (self.held()
                    || self.isolate_corruption(|| self.relevant(ids, controller), true)?)
            {
                self.retain(ids)?;
            }
            commit()
        })
    }
    /// Record the old attention snapshot before replacing
    /// it, then the new one after file and directory sync.
    pub fn record(
        &self,
        kind: &str,
        id: &str,
        value: &Value,
        ids: &[String],
        controller: Option<&str>,
    ) -> Result<()> {
        if self.held() {
            return Ok(());
        }
        self.isolate_corruption(
            || {
                if self.relevant(ids, controller)? {
                    self.capture(kind, id, value, ids)?
                }
                Ok(())
            },
            (),
        )
    }
    fn capture_workflows(&self, ids: &mut HashSet<String>) -> Result<()> {
        let workflows = WorkflowStore::new(&self.root, Default::default());
        let runs = workflows.runs()?;
        for (id, run) in runs {
            let session_ids: Vec<_> = std::iter::once(&run["ownerSessionId"])
                .chain(list(&run, "participantSessionIds"))
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if !session_ids.iter().any(|id| ids.contains(id)) {
                continue;
            }
            ids.extend(session_ids.iter().cloned());
            self.capture("workflow", &id, &run, &session_ids)?;
            for msg in workflows.messages(&id)? {
                self.capture(
                    "workflow",
                    string(&msg, "id")?,
                    &msg,
                    &[
                        string(&msg, "fromSessionId")?.into(),
                        string(&msg, "toSessionId")?.into(),
                    ],
                )?;
            }
        }
        Ok(())
    }
    // A held shard reserves deletion protection for EVERY writer. Those
    // reservations cannot establish a relationship to the resident. Keep
    // verifying all archived copies and protecting all pins, but only follow
    // links rooted in the resident or its actual ownership/audit history
    // when requiring fresh provider originals.
    fn linked_sessions(
        &self,
        residents: &HashSet<String>,
        controller: Option<&str>,
    ) -> Result<HashSet<String>> {
        let sources = self.sources()?;
        let direct = self
            .readers
            .coordination
            .read_evidence_for(residents, residents, controller)?;
        let mut linked = residents.clone();
        for subject in list(&direct, "subjects") {
            if let Some(id) = subject["resources"]["sessionId"].as_str() {
                linked.insert(id.to_owned());
            }
        }
        let mut edges = HashMap::<String, Vec<String>>::new();
        for source in sources {
            let mut ids = list(&source, "sessionIds").iter().filter_map(Value::as_str);
            let Some(first) = ids.next() else { continue };
            for other in ids {
                edges
                    .entry(first.to_owned())
                    .or_default()
                    .push(other.to_owned());
                edges
                    .entry(other.to_owned())
                    .or_default()
                    .push(first.to_owned());
            }
        }
        let mut pending: Vec<_> = linked.iter().cloned().collect();
        while let Some(id) = pending.pop() {
            for next in edges.remove(&id).unwrap_or_default() {
                if linked.insert(next.clone()) {
                    pending.push(next);
                }
            }
        }
        Ok(linked)
    }

    pub fn capture_sources(&self, controller: Option<&str>) -> Result<Vec<Value>> {
        let residents: HashSet<String> = self.pins()?.into_iter().collect();
        if residents.is_empty() {
            return Ok(Vec::new());
        }
        self.evidence_safety()?;
        let mut ids = self.linked_sessions(&residents, controller)?;
        let evidence = self
            .readers
            .coordination
            .read_evidence_for(&ids, &residents, controller)?;
        let mut by_subject = HashMap::new();
        for subject in list(&evidence, "subjects") {
            let id = string(subject, "subjectId")?;
            let sessions = subject["resources"]["sessionId"]
                .as_str()
                .map(str::to_owned)
                .into_iter()
                .collect::<Vec<_>>();
            ids.extend(sessions.iter().cloned());
            self.capture(
                "worker-event",
                &format!("ownership:{id}"),
                subject,
                &sessions,
            )?;
            by_subject.insert(id, sessions);
        }
        let instructions = self
            .readers
            .instructions
            .lock()
            .list(None)
            .map_err(|e| errors::ordinary(errors::instruction_syntax(e)))?;
        for r in instructions {
            let sessions = instruction_session_ids(&r);
            if sessions.iter().any(|id| ids.contains(id)) {
                ids.extend(sessions.iter().cloned());
                self.capture("instruction", string(&r, "id")?, &r, &sessions)?;
            }
        }
        for event in list(&evidence, "events") {
            let worker = string(event, "workerId")?;
            if let Some(sessions) = by_subject.get(worker) {
                self.capture(
                    "worker-event",
                    &format!("event:{worker}:{}", string(event, "eventId")?),
                    event,
                    sessions,
                )?;
            }
        }
        for wait in attention(&self.root)? {
            let actor = string(&wait, "actorSessionId")?;
            if !ids.contains(actor) {
                continue;
            }
            let sessions = std::iter::once(actor)
                .chain(
                    list(&wait["statement"], "targets")
                        .iter()
                        .filter_map(|t| t["sessionId"].as_str()),
                )
                .map(str::to_owned)
                .collect::<Vec<_>>();
            ids.extend(sessions.iter().cloned());
            self.capture("attention", string(&wait, "epoch")?, &wait, &sessions)?;
        }
        self.capture_workflows(&mut ids)?;
        for session in self.sessions()? {
            let id = string(&session, "id")?;
            if !ids.contains(id) {
                continue;
            }
            let sessions = [id.to_owned()];
            self.capture("artifact", &format!("session:{id}"), &session, &sessions)?;
            let mut cursor = 0;
            loop {
                let page = jsjson::Document(self.transcript(|t| t.read(id, cursor, 1000))?);
                for event in list(&page, "events") {
                    let kind = if event["kind"] == "instruction" {
                        "instruction"
                    } else {
                        "turn"
                    };
                    self.capture(
                        kind,
                        &format!("thread:{}", string(event, "id")?),
                        event,
                        &sessions,
                    )?;
                }
                let next = number(&page, "nextCursor");
                if next <= cursor || list(&page, "events").is_empty() {
                    break;
                }
                cursor = next;
            }
            if let Err(e) = self.env.capture_native(self, &session) {
                if e.code() != "NATIVE_SOURCE_MISSING" {
                    return Err(e);
                }
                let prefix = format!("native:{id}:");
                if !self
                    .sources()?
                    .iter()
                    .any(|r| r["id"].as_str().is_some_and(|s| s.starts_with(&prefix)))
                {
                    return Err(plain("STRIGOI_NATIVE_SOURCE_UNAVAILABLE"));
                }
            }
        }
        self.sources()
    }
    pub fn verify_continuity(
        &self,
        state: &Value,
        controller: Option<&str>,
    ) -> Result<HashSet<String>> {
        self.verify(&self.capture_sources(controller)?)?;
        self.verify(&self.sources()?)?;
        self.confirm_archive()?;
        let mut protected: HashSet<_> = self
            .pins()?
            .into_iter()
            .chain(self.source_pins()?)
            .collect();
        for d in list(&self.evidence_safety()?, "deletions") {
            protected.insert(string(d, "sessionId")?.into());
        }
        for packet in super::packets::references(state) {
            self.visit_packet(packet, |_, sources| {
                for source in sources.as_array().ok_or_else(super::super::corrupt)? {
                    protected.extend(
                        list(source, "sessionIds")
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned),
                    );
                }
                Ok(())
            })?;
        }
        self.verified();
        Ok(protected)
    }
}
