use super::*;
use std::sync::atomic::Ordering;

fn safety(body: &[u8]) -> Result<Value> {
    let doc = jsjson::document(&String::from_utf8_lossy(body))?;
    let state = &doc["state"];
    require(
        doc.as_object().is_some_and(|o| o.len() == 2)
            && state.as_object().is_some_and(|o| o.len() == 3)
            && state["schemaVersion"] == 1
            && state["retainedSessionIds"].is_array()
            && state["deletions"].is_array(),
    )?;
    let retained = list(state, "retainedSessionIds");
    let mut ids = HashSet::new();
    for id in retained {
        require(id.as_str().is_some_and(wire::uuid))?;
        ids.insert(id.as_str());
    }
    let mut deletions = Vec::new();
    for deletion in list(state, "deletions") {
        let id = string(deletion, "sessionId")?;
        let phase = string(deletion, "phase")?;
        require(
            deletion.as_object().is_some_and(|o| o.len() == 2)
                && wire::uuid(id)
                && ids.insert(Some(id))
                && matches!(phase, "complete" | "pending"),
        )?;
        deletions.push(json!({"sessionId":id,"phase":phase}));
    }
    let state = json!({"schemaVersion":1,"retainedSessionIds":retained,"deletions":deletions});
    require(doc["sha256"] == hash(&state)?)?;
    Ok(state)
}

impl StrigoiStore {
    pub fn evidence_safety(&self) -> Result<Value> {
        self.with_authority(|| {
            let path = self.dir.join("evidence-safety.json");
            if let Some(body) = files::optional(std::fs::read(path))? {
                return safety(&body).map_err(|_| plain("STRIGOI_EVIDENCE_SAFETY_CORRUPT"));
            }
            if self
                .dir
                .join("evidence-safety.json.initialized")
                .try_exists()?
            {
                return Err(plain("STRIGOI_EVIDENCE_SAFETY_MISSING"));
            }
            Ok(json!({"schemaVersion":1,"retainedSessionIds":[],"deletions":[]}))
        })
    }
    fn save_safety(&self, state: &Value) -> Result<()> {
        let path = self.dir.join("evidence-safety.json");
        let body = wire::line(&json!({"state":state,"sha256":hash(state)?}))?;
        if files::optional(std::fs::read(&path))?.as_ref() == Some(&body) {
            files::sync_private_file(&path)?;
        } else {
            files::write_atomic_private_file(&path, body)?;
        }
        files::write_atomic_private_file(
            &self.dir.join("evidence-safety.json.initialized"),
            "1\n",
        )?;
        (self.pins_changed)();
        Ok(())
    }
    pub fn assert_retainable(&self, ids: &[String]) -> Result<()> {
        if list(&self.evidence_safety()?, "deletions")
            .iter()
            .any(|d| ids.iter().any(|id| d["sessionId"] == *id))
        {
            return Err(plain("STRIGOI_EVIDENCE_DELETING"));
        }
        Ok(())
    }
    pub fn retain(&self, ids: &[String]) -> Result<()> {
        self.with_authority(|| {
            self.assert_retainable(ids)?;
            let mut state = self.evidence_safety()?;
            let mut all: Vec<_> = list(&state, "retainedSessionIds")
                .iter()
                .filter_map(Value::as_str)
                .chain(ids.iter().map(String::as_str))
                .collect();
            all.sort();
            all.dedup();
            state["retainedSessionIds"] = json!(all);
            self.save_safety(&state)
        })
    }

    pub(crate) fn deletion_authority<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        self.with_authority(|| {
            super::super::OrchestratorStore::with_binding_authority(&self.root, work)?
        })
    }

    /// The caller performs durable relevance checks under this same authority.
    /// A failed destructive callback leaves pending evidence, including on retry.
    pub fn with_deletion<T>(
        &self,
        id: &str,
        check: impl FnOnce() -> Result<()>,
        commit: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.with_deletion_result(id, check, commit, std::convert::identity)
    }

    // Keep callback errors (including observer RPC errors) intact. Only the
    // pending/complete transitions run under the canonical binding authority.
    pub(crate) fn with_deletion_result<T, E>(
        &self,
        id: &str,
        check: impl FnOnce() -> Result<()>,
        commit: impl FnOnce() -> std::result::Result<T, E>,
        error: impl Fn(StoreError) -> E,
    ) -> std::result::Result<T, E> {
        self.deletion_authority(|| {
            if self.owner.deleting.lock().contains(id) {
                return Err(plain("STRIGOI_EVIDENCE_DELETING"));
            }
            if self.held() {
                return Err(plain("STRIGOI_EVIDENCE_REFERENCED"));
            }
            check()?;
            let mut state = self.evidence_safety()?;
            if list(&state, "retainedSessionIds").iter().any(|r| r == id) {
                return Err(plain("STRIGOI_EVIDENCE_REFERENCED"));
            }
            let deletions = state["deletions"]
                .as_array_mut()
                .ok_or_else(super::super::corrupt)?;
            if !deletions.iter().any(|d| d["sessionId"] == id) {
                deletions.push(json!({"sessionId":id,"phase":"pending"}))
            }
            self.save_safety(&state)?;
            self.owner.deleting.lock().insert(id.to_owned());
            Ok(())
        })
        .map_err(&error)?;
        struct Running<'a>(&'a Authority, &'a str);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.deleting.lock().remove(self.1);
            }
        }
        let _running = Running(&self.owner, id);
        let result = commit()?;
        self.deletion_authority(|| {
            let mut state = self.evidence_safety()?;
            let deletion = state["deletions"]
                .as_array_mut()
                .and_then(|a| a.iter_mut().find(|d| d["sessionId"] == id))
                .ok_or_else(|| plain("STRIGOI_EVIDENCE_SAFETY_CORRUPT"))?;
            deletion["phase"] = "complete".into();
            self.save_safety(&state)
        })
        .map_err(error)?;
        Ok(result)
    }
    pub fn reconcile_deletions(
        &self,
        visible: &HashSet<String>,
        confirm_catalog: impl FnOnce() -> Result<()>,
    ) -> Result<HashSet<String>> {
        self.with_authority(|| {
            let mut state = self.evidence_safety()?;
            let mut interrupted = HashSet::new();
            let mut changed = false;
            for d in state["deletions"]
                .as_array_mut()
                .ok_or_else(super::super::corrupt)?
            {
                let id = string(d, "sessionId")?;
                if visible.contains(id) {
                    interrupted.insert(id.to_owned());
                } else if d["phase"] == "pending" {
                    d["phase"] = "complete".into();
                    changed = true;
                }
            }
            if changed {
                confirm_catalog()?;
                self.save_safety(&state)?;
            }
            Ok(interrupted)
        })
    }
    pub fn held(&self) -> bool {
        self.owner.held.load(Ordering::Acquire)
    }
    pub(super) fn verified(&self) {
        self.owner.held.store(false, Ordering::Release)
    }
    pub fn hold_evidence(&self, detail: &str, startup: bool) -> Result<()> {
        self.owner.held.store(true, Ordering::Release);
        self.with_authority(|| {
            let mut state = self.read()?;
            if !startup && state.get("hold").is_some() {
                return Ok(());
            }
            let revision = number(&state, "revision");
            state["hold"] =
                json!({"code":"continuity-evidence-unavailable","detail":detail,"sourceIds":[]});
            state["revision"] = (revision + 1).into();
            state["updatedAt"] = self.env.now().into();
            let kind = if startup { "retention" } else { "archive" };
            self.compare_and_swap(
                revision,
                &format!("{kind}-hold:{}", self.env.uuid()),
                &state,
            )?;
            Ok(())
        })
    }
    pub fn isolate_corruption<T>(
        &self,
        work: impl FnOnce() -> Result<T>,
        fallback: T,
    ) -> Result<T> {
        match work() {
            Err(e)
                if matches!(
                    e.code(),
                    "STRIGOI_CORRUPT_PINS" | "STRIGOI_MISSING_PIN_INDEX"
                ) =>
            {
                self.hold_evidence(&format!("StrigoiArchiveError: {e}"), false)?;
                Ok(fallback)
            }
            Err(e) if e.code() == "STRIGOI_CORRUPT_STATE" => {
                self.owner.held.store(true, Ordering::Release);
                Ok(fallback)
            }
            other => other,
        }
    }
}

/// A failure to prove the complete set of protected IDs inhibits retention
/// globally. An empty set alone is never permission to delete on this path.
pub struct StartupEvidence {
    pub protected_session_ids: HashSet<String>,
    pub skip_destructive_retention: bool,
    pub interrupted: HashSet<String>,
    pub error: Option<StoreError>,
}
impl StrigoiStore {
    /// P2-MERGE(p2-startup): after opening the transcript/catalog and before
    /// any compaction or deletion, supply the shared controller derivation.
    pub fn startup_evidence(&self, controller: impl FnOnce(&Value) -> String) -> StartupEvidence {
        let mut interrupted = HashSet::new();
        let startup = || -> Result<HashSet<String>> {
            let sessions = super::super::SessionStore::new(&self.root).load()?;
            let visible = sessions
                .iter()
                .filter_map(|s| s["id"].as_str())
                .map(str::to_owned)
                .collect();
            interrupted = self.reconcile_deletions(&visible, || {
                files::sync_private_file(&self.root.join("sessions/catalog.jsonl"))
            })?;
            let mut pins: HashSet<_> = self.pins()?.into_iter().collect();
            self.source_pins()?;
            let state = self.read()?;
            let id = state.get("activeBinding").map(controller);
            pins.extend(self.verify_continuity(&state, id.as_deref())?);
            Ok(pins)
        };
        match startup() {
            Ok(protected_session_ids) => StartupEvidence {
                protected_session_ids,
                interrupted,
                skip_destructive_retention: false,
                error: None,
            },
            Err(error) => {
                let name = match error.code() {
                    "STRIGOI_CORRUPT_PINS" | "STRIGOI_MISSING_PIN_INDEX" => "StrigoiArchiveError",
                    "STRIGOI_CORRUPT_STATE" | "STRIGOI_SESSION_CONFLICT" => "StrigoiStoreError",
                    "ATTENTION_CORRUPT" => "AttentionError",
                    s if s.starts_with("ARTIFACT_") => "ArtifactStoreError",
                    _ => "Error",
                };
                // The very journal that would contain the hold can itself be
                // unreadable. Keep the in-process fence and the original cause.
                let _ = self.hold_evidence(&format!("{name}: {error}"), true);
                StartupEvidence {
                    protected_session_ids: HashSet::new(),
                    skip_destructive_retention: true,
                    interrupted,
                    error: Some(error),
                }
            }
        }
    }
    pub(crate) fn before_delete(&self, id: &str, controller: Option<&str>) -> Result<()> {
        if self.held()
            || self.relevant(&[id.to_owned()], controller)?
            || self.source_pins()?.contains(id)
        {
            return Err(plain("STRIGOI_EVIDENCE_REFERENCED"));
        }
        Ok(())
    }

    pub fn delete_session<T>(
        &self,
        id: &str,
        controller: Option<&str>,
        commit: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.with_deletion(id, || self.before_delete(id, controller), commit)
    }
    /// Phase 3 passes only positively bound originals. Explicit verification
    /// must be able to recapture repaired native sources even on a held shard.
    pub fn record_native(
        &self,
        id: &str,
        source_id: &str,
        message: &Value,
        controller: Option<&str>,
    ) -> Result<()> {
        let ids = [id.to_owned()];
        self.isolate_corruption(
            || {
                if self.relevant(&ids, controller)? {
                    self.capture("turn", &format!("native:{id}:{source_id}"), message, &ids)?;
                }
                Ok(())
            },
            (),
        )
    }
    /// Phase 3 passes full events before transcript text elision.
    pub fn record_event(&self, event: &Value, controller: Option<&str>) -> Result<()> {
        let ids = [string(event, "sessionId")?.to_owned()];
        self.with_authority(|| {
            if self.held() || self.isolate_corruption(|| self.relevant(&ids, controller), true)? {
                self.with_references(&ids, controller, || {
                    let kind = if event["kind"] == "instruction" {
                        "instruction"
                    } else {
                        "turn"
                    };
                    self.record(
                        kind,
                        &format!("thread:{}", string(event, "id")?),
                        event,
                        &ids,
                        controller,
                    )
                })?;
            }
            Ok(())
        })
    }
    pub fn observe_instruction(&self, record: &Value) -> Result<Option<Value>> {
        let target = list(record, "continuations")
            .last()
            .and_then(|r| r["effectiveTargetSessionId"].as_str())
            .unwrap_or(string(record, "targetSessionId")?);
        let mut transcripts = super::super::ThreadTranscriptStore::new(&self.root);
        let ledger = jsjson::Document(transcripts.read_completion_ledger(target)?);
        Ok(super::super::indexed_instruction_receipt(record, &ledger))
    }
}
