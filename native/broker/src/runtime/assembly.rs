//! Launch, registration and cleanup. Recovery reads native receipts before
//! the shared projection recovery routine rewrites a lost generation.
mod recovery;
use super::{
    contract::*,
    registry::{Adapter, Effect, LiveSession, Stage},
    timestamp,
};
pub(crate) use recovery::{initial_receipt, managed_peer};
use serde_json::{Value, json};
use std::sync::Arc;

pub trait LaunchHooks: Send + Sync {
    fn phase(&self, _phase: &'static str) {}
    fn acquire(&self) -> Task<'_, Box<dyn Send>> {
        Box::pin(async { Ok(Box::new(()) as Box<dyn Send>) })
    }
    fn before_spawn<'a>(&'a self, _record: &'a SessionRecord) -> Task<'a> {
        Box::pin(async { Ok(()) })
    }
    /// Reserved host launches can execute the final synchronous spawn on
    /// the authority owner after before_spawn and provisional persistence.
    fn reserved_host(
        &self,
        _spec: &ProviderLaunchSpec,
        _limit: usize,
    ) -> Option<Task<'_, RuntimeHandle>> {
        None
    }
    fn creation_failed(&self) {}
}
impl LaunchHooks for () {}

/// One activation per preparation. The executor supplies the actual spawn so
/// a prepared backend never has to bypass admission to return its own handle.
pub struct Activation<'a> {
    hooks: &'a dyn LaunchHooks,
    factory: &'a dyn SessionRuntimeAdapter,
    replay_bytes: usize,
    delegated: bool,
}
impl Activation<'_> {
    pub async fn run<F>(
        self,
        record: &SessionRecord,
        spawn: impl FnOnce() -> F + Send,
    ) -> Result<RuntimeHandle>
    where
        F: Future<Output = Result<RuntimeHandle>> + Send,
    {
        let _guard = self.hooks.acquire().await?;
        self.hooks.before_spawn(record).await?;
        self.hooks.phase("spawn");
        spawn().await
    }

    pub async fn host(
        self,
        record: &SessionRecord,
        launch: ProviderLaunchSpec,
    ) -> Result<RuntimeHandle> {
        if record["executor"] == "orbstack-container" {
            return Err(RegistryError::new(
                "EXECUTOR_UNAVAILABLE",
                "EXECUTOR_UNAVAILABLE",
            ));
        }
        let Self {
            hooks,
            factory,
            replay_bytes,
            delegated,
        } = self;
        self.run(record, || async {
            let handle = match hooks.reserved_host(&launch, replay_bytes) {
                Some(spawn) => spawn.await,
                None => factory.create(&launch, replay_bytes).await,
            };
            if !delegated && handle.is_err() {
                hooks.creation_failed()
            }
            handle
        })
        .await
    }
}

pub struct SessionRuntimeAssembly {
    pub registry: RegistryHandle,
    pub factory: Arc<dyn SessionRuntimeAdapter>,
    pub executions: Option<Arc<dyn Executor>>,
    pub turns: Option<Arc<dyn TurnObservationPort>>,
}
impl SessionRuntimeAssembly {
    pub fn host(registry: RegistryHandle) -> Self {
        Self {
            registry,
            factory: Arc::new(super::HostExecutor),
            executions: None,
            turns: None,
        }
    }
    pub async fn spawn_prepared_launch(
        &self,
        adapter: &dyn ProviderSessionAdapter,
        record: &mut SessionRecord,
        plan: LaunchPlan,
        hooks: &dyn LaunchHooks,
    ) -> Result<RuntimeHandle> {
        hooks.phase("prepare");
        let result = async {
            if record["executor"] == "orbstack-container" && self.executions.is_none() {
                return Err(RegistryError::new(
                    "EXECUTOR_UNAVAILABLE",
                    "EXECUTOR_UNAVAILABLE",
                ));
            }
            if !plan.files.is_empty() {
                prepare_files(plan.files.clone()).await?;
            }
            adapter.prepare_launch(record, &plan).await?;
            let limit = self.registry.replay_bytes_for(record);
            let delegated = record["kind"] != "orchestrator" && self.executions.is_some();
            let activate = Activation {
                hooks,
                factory: self.factory.as_ref(),
                replay_bytes: limit,
                delegated,
            };
            let handle = if delegated && let Some(executor) = &self.executions {
                executor.start(record, plan.launch, limit, activate).await?
            } else {
                activate.host(record, plan.launch).await?
            };
            if let Err(error) = adapter.verify_launch(handle.as_ref()).await {
                let _ = handle.kill(None);
                return Err(error);
            }
            Ok(handle)
        }
        .await;
        if result.is_err() {
            let _ = self
                .registry
                .cleanup_with(Some(adapter), record, "launch-failed")
                .await;
        }
        result
    }
    pub async fn resume_session_runtime(
        &self,
        session: &LiveSession,
        adapter: &dyn ProviderSessionAdapter,
        record: &mut SessionRecord,
        plan: LaunchPlan,
        previous: Option<RuntimeHandle>,
    ) -> Result<RuntimeHandle> {
        let (serial, epoch) = {
            let r = session.lock();
            (r.launch_tail.clone(), r.epoch)
        };
        let _owned = serial.lock().await;
        let result = self.spawn_prepared_launch(adapter, record, plan, &()).await;
        if result.is_err() {
            let mut r = session.lock();
            if r.is_current(epoch) && r.handle.is_none() {
                r.handle = previous
            }
        }
        result
    }
    pub async fn register_session(&self, session: &LiveSession) -> Result<()> {
        let record = session.lock().record.clone();
        let id = record["id"].as_str().unwrap_or_default();
        self.registry
            .effects
            .apply(Effect::Persist(record.clone()))
            .await?;
        if let Some(parent_id) = record["parentSessionId"].as_str() {
            let parent = self.registry.session(parent_id)?;
            let changed = {
                let mut r = parent.lock();
                let children = r.record["childIds"].as_array_mut().ok_or_else(|| {
                    RegistryError::new("SESSION_NOT_FOUND", "Invalid parent record")
                })?;
                if children.iter().any(|v| v == id) {
                    false
                } else {
                    children.push(id.into());
                    r.record["updatedAt"] = timestamp().into();
                    true
                }
            };
            if changed {
                self.registry.persist(&parent).await?
            }
        }
        let event = json!({
            "provider": record["provider"], "model": record["model"], "role": record["role"],
            "parentSessionId": record["parentSessionId"], "pid": record["pid"],
            "executionState": record["executionState"]
        });
        self.registry.event(id, "session.created", event).await?;
        let data = json!({
            "provider": record["provider"], "model": record["model"],
            "executionState": record["executionState"]
        });
        self.registry
            .transcript(id, "lifecycle", "broker", "session created", data)
            .await
    }
    /// A failed Scout is already terminal on its first durable write. The caller
    /// provides the provider track's sanitized launchRecord, never its raw spec.
    pub async fn preserve_failed_scout_launch(
        &self,
        mut record: SessionRecord,
        phase: &str,
        message: &str,
        sanitized: Option<Value>,
    ) -> Result<()> {
        if !record["scout"].is_object() {
            return Ok(());
        }
        if let Some(launch) = sanitized {
            record["launchRecord"] = launch
        }
        let at = timestamp();
        record["scout"]["canary"] = json!({"status":"failed","failedAt":at,"reason":message});
        record["scout"]["terminalState"] = "failed".into();
        record["scout"]["launchFailure"] = json!({"phase":phase,"failedAt":at,"message":message});
        record["executionState"] = "failed".into();
        record["attentionState"] = "failed".into();
        record["pid"] = 0.into();
        record["exitCode"] = 1.into();
        record["updatedAt"] = at.clone().into();
        record["meaningfulUpdatedAt"] = at.into();
        let preview = crate::jsjson::utf16_slice(
            &format!("Scout launch failed during {phase}: {message}"),
            0,
            Some(600),
        );
        record["latestPreview"] = preview.clone().into();
        record["latestPreviewKind"] = "none".into();
        let id = record["id"].as_str().unwrap_or_default().to_owned();
        let path = record["scout"]["reportPath"].clone();
        let session = self.registry.insert(record, true)?;
        session.lock().latest_result = Some(preview);
        if self.register_session(&session).await.is_err() {
            let _ = self.registry.persist(&session).await;
        }
        let data = json!({"phase":phase,"message":message});
        let _ = self
            .registry
            .event(
                &id,
                "scout.launch.failed",
                json!({"phase":phase,"message":message,"reportPath":path}),
            )
            .await;
        let _ = self
            .registry
            .event(&id, "scout.canary.failed", data.clone())
            .await;
        let _ = self
            .registry
            .transcript(&id, "lifecycle", "broker", "Scout launch failed", data)
            .await;
        self.registry.update(&id);
        Ok(())
    }
}
async fn prepare_files(files: Vec<LaunchFile>) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        use std::{io::Write, os::unix::fs::PermissionsExt};
        for file in files {
            if !file.path.is_absolute() || !matches!(file.mode, 0o600 | 0o700) {
                return Err(RegistryError::new(
                    "INVALID_LAUNCH_FILE",
                    "Expected an absolute private launch file",
                ));
            }
            crate::store::files::write_atomic_private_body(
                &file.path,
                |out| {
                    out.write_all(&file.body)?;
                    out.set_permissions(std::fs::Permissions::from_mode(file.mode))?;
                    Ok(())
                },
                || Ok(()),
            )
            .map_err(|e| RegistryError::new("LAUNCH_FILE_ERROR", e.to_string()))?;
        }
        Ok(())
    })
    .await
    .map_err(std::io::Error::other)?
}
impl LiveRegistry {
    pub async fn cleanup_launch_artifacts(
        &self,
        record: &SessionRecord,
        reason: &str,
    ) -> Result<()> {
        let adapter: Option<Adapter> = self
            .adapter(record["provider"].as_str().unwrap_or_default())
            .ok();
        self.cleanup_with(adapter.as_deref(), record, reason).await
    }
    async fn cleanup_with(
        &self,
        adapter: Option<&dyn ProviderSessionAdapter>,
        record: &SessionRecord,
        reason: &str,
    ) -> Result<()> {
        let id = record["id"].as_str().unwrap_or_default();
        let mut errors = vec![];
        if let Some(adapter) = adapter
            && let Err(e) = adapter.cleanup_launch(record).await
        {
            errors.push(e.message)
        }
        if reason == "session-deleted" {
            if record["profile"] == "scout"
                && let Err(e) = self
                    .effects
                    .apply(Effect::DiscardScoutReports(id.into()))
                    .await
            {
                errors.push(e.message)
            }
            for effect in [
                Effect::DropClaudeBinding(id.into()),
                Effect::DropCodexBinding(id.into()),
                Effect::DropTurnLedger(id.into()),
            ] {
                if let Err(e) = self.effects.apply(effect).await {
                    if e.message.starts_with("STRIGOI_EVIDENCE_") {
                        return Err(e);
                    }
                    errors.push(e.message)
                }
            }
        }
        for message in errors {
            let _ = self
                .transcript(
                    id,
                    "lifecycle",
                    "broker",
                    "provider launch artifact cleanup failed",
                    json!({"reason":reason,"message":message}),
                )
                .await;
        }
        Ok(())
    }
}
