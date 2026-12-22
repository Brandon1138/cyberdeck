use super::*;
use crate::store::files;
use bytes::Bytes;

pub(super) struct Effects(pub Weak<SessionCore>);
impl Effects {
    fn core(&self) -> Result<Arc<SessionCore>> {
        self.0.upgrade().ok_or_else(|| internal("Registry closed"))
    }
}
impl SessionEffects for Effects {
    fn apply(&self, effect: Effect) -> Task<'_> {
        Box::pin(async move {
            let core = self.core()?;
            if matches!(effect, Effect::SweepRetention) {
                return core.sweep().await;
            }
            blocking(move || core.effect(effect)).await
        })
    }
    fn stage(&self, stage: Stage, session: LiveSession, epoch: u64) -> Task<'_, bool> {
        Box::pin(async move {
            let core = self.core()?;
            if !session.lock().is_current(epoch) {
                return Ok(false);
            }
            match stage {
                Stage::ScoutExit(exit) => core.scout_exit(&session, exit).await,
                Stage::RecoverScout => core.recover_scout(&session).await,
                _ => core.stage(stage, session, epoch).await,
            }
        })
    }
    fn assert_may_consume(&self, id: &str) -> Result<()> {
        let core = self.core()?;
        if let Some(gate) = core.budget.get() {
            gate(id)?
        }
        Ok(())
    }
    fn resident_link_lost(&self, id: &str) {
        if let Some(core) = self.0.upgrade() {
            *core.maintenance.lock() = Some(id.into());
        }
    }
    fn observe_output(&self, r: &mut RuntimeSession, data: &Bytes) {
        if let Some(core) = self.0.upgrade() {
            if r.headless() {
                core.scout_output(r, data)
            } else if r.active() {
                core.output(r)
            }
        }
    }
    fn rendered(&self, r: &mut RuntimeSession, at: &str) {
        if let Some(core) = self.0.upgrade() {
            core.prompt(r, at)
        }
    }
    fn human_input(&self, r: &mut RuntimeSession, data: &Bytes) {
        if let Some(core) = self.0.upgrade() {
            core.human_input(r, data)
        }
    }
    fn release_budget(&self, r: &mut RuntimeSession) {
        if let Some(core) = self.0.upgrade() {
            core.cancel_scout(r.id())
        }
    }
    fn freeze_screen_turns(&self, r: &mut RuntimeSession) {
        if let Some(core) = self.0.upgrade() {
            core.freeze_turns(r)
        }
    }
    fn discard_screen_turns(&self, r: &mut RuntimeSession) {
        if let Some(core) = self.0.upgrade() {
            core.discard(r)
        }
    }
    fn finish_finalization(&self, r: &mut RuntimeSession) {
        if let Some(core) = self.0.upgrade() {
            core.native.remove(r.id())
        }
    }
    fn modal(&self, r: &RuntimeSession) -> Option<Value> {
        self.0.upgrade()?.modal.get()?.as_ref()(r)
    }
}
impl TurnObservationPort for Effects {
    fn read_completion_ledger<'a>(&'a self, id: &'a str) -> Task<'a, Value> {
        Box::pin(async move {
            let core = self.core()?;
            let id = id.to_owned();
            blocking(move || core.ledger(&id).map_err(store_err)).await
        })
    }
    fn observe_provider_turns(&self, input: CaptureWorkerTurns) -> Task<'_, WorkerTurnObservation> {
        Box::pin(async move {
            let core = self.core()?;
            blocking(move || Ok(core.sample(&input)?.observation)).await
        })
    }
    fn refresh_native_readiness(
        &self,
        input: CaptureWorkerTurns,
        prior: WorkerTurnObservation,
    ) -> Task<'_, Option<WorkerTurnObservation>> {
        Box::pin(async move {
            let core = self.core()?;
            let mut sample = super::observation::Sample {
                observation: prior,
                model: None,
            };
            core.codex_readiness(&input, &mut sample, true).await;
            Ok((sample.observation.native_readiness.is_some()
                || sample.observation.native_bootstrap.is_some())
            .then_some(sample.observation))
        })
    }
    fn commit_provider_turns(&self, observation: WorkerTurnObservation) -> Task<'_, Vec<Value>> {
        Box::pin(async move {
            let core = self.core()?;
            blocking(move || {
                let receipts = core.commit(&observation).map_err(store_err)?;
                if let Ok(record) = core.get(&observation.session_id)
                    && record["executor"] == "orbstack-container"
                {
                    for row in &receipts {
                        if row["data"]["nativeActivity"].is_object() {
                            core.capture_activity(|c| {
                                let _ = c.capture_completed(&record, row, None);
                            });
                        }
                    }
                }
                Ok(receipts)
            })
            .await
        })
    }
}
impl SessionCore {
    /// Background updates can be superseded. A rendered input requires
    /// proof that the serialized catalog writer actually accepted its generation.
    pub(super) fn persist_current(&self, record: &Value) -> Result<bool> {
        let id = text(&record["id"]);
        let mut catalog = self.writers.catalog.lock();
        // Re-snapshot under the same serialization lock as operator
        // edits. Do not resurrect a removed or replaced generation.
        let current = match self.registry().session(id) {
            Ok(session) => {
                let r = session.lock();
                if r.record["generation"] != record["generation"]
                    || r.inputs.cancelled
                    || r.deleting
                {
                    return Ok(false);
                }
                r.record.clone()
            }
            // Admission persists a recovery anchor before spawn. The
            // TS catalog only publishes the session once it owns a
            // handle. A failed launch cannot leave a phantom member.
            Err(_) if record["executionState"] == "starting" => {
                catalog.put(record).map_err(store_err)?;
                return Ok(true);
            }
            Err(_) => return Ok(false),
        };
        catalog.put(&current).map_err(store_err)?;
        self.sessions.shared.committed_record(id, Some(&current));
        self.sessions.session_updated();
        Ok(true)
    }
    pub(super) fn effect(&self, effect: Effect) -> Result<()> {
        match effect {
            Effect::Persist(record) => self.persist_current(&record).map(drop),
            Effect::Event(event) => {
                let _serial = self.events.lock();
                store::Journal::new(self.root())
                    .append(&event)
                    .map_err(store_err)
            }
            Effect::Transcript(event) => self.append(&event).map(drop).map_err(store_err),
            Effect::Retire(observation) => self.retire(&observation),
            Effect::SweepRetention => unreachable!("async retention"),
            Effect::DropClaudeBinding(id) => {
                self.drop_artifact(&id, "claude-conversations")?;
                self.drop_artifact(&id, "antigravity-conversations")
            }
            Effect::DropCodexBinding(id) => self.drop_artifact(&id, "codex-conversations"),
            Effect::DropTurnLedger(id) => self.drop_artifact(&id, "turn-ledgers"),
            Effect::DiscardScoutReports(id) => {
                check_id(&id)?;
                let dir = self.root().join("scouts").join(id);
                match files::optional(dir.symlink_metadata())? {
                    Some(m) if m.is_dir() => std::fs::remove_dir_all(dir)?,
                    Some(_) => std::fs::remove_file(dir)?,
                    None => (),
                }
                Ok(())
            }
        }
    }
    fn drop_artifact(&self, id: &str, kind: &str) -> Result<()> {
        check_id(id)?;
        let evidence = &self.writers.evidence;
        evidence.deletion_authority(||{
            let controller=evidence.read()?.get("activeBinding").map(super::super::retirement::controller_id);
            evidence.before_delete(id,controller.as_deref())?;
            if kind=="turn-ledgers"{
                self.append(&json!({"sessionId":id,"kind":"lifecycle","source":"broker","text":"turn ledger retired","data":{"turnLedgerRetired":true}}))?;
                files::sync_private_file(&self.root().join("threads/semantic-transcript.jsonl"))?;
            }else{
                files::optional(std::fs::remove_file(self.root().join(format!("containers/native-bindings/{id}.json"))))?;
            }
            files::optional(std::fs::remove_file(self.root().join(format!("threads/{kind}/{id}.json"))))?;
            Ok(())
        }).map_err(store_err)
    }
}
fn check_id(id: &str) -> Result<()> {
    if crate::projection::sessions::valid_uuid(id) {
        Ok(())
    } else {
        Err(internal("Invalid session id"))
    }
}
