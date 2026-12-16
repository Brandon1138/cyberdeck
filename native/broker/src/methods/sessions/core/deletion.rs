use super::super::retirement;
use super::*;
struct Deleting(LiveSession);
impl Drop for Deleting {
    fn drop(&mut self) {
        self.0.lock().deleting = false
    }
}

impl SessionCore {
    pub(in crate::methods::sessions) async fn delete(&self, id: String) -> MethodResult {
        let _op = self.operations.read().await;
        if self.closing.load(Ordering::Acquire) {
            return Err(rpc(internal("Broker is shutting down")));
        }
        self.delete_owned(id).await
    }
    async fn delete_owned(&self, id: String) -> MethodResult {
        let core = self.owner();
        let key = id.clone();
        let session = self.registry().session(&id).map_err(rpc)?;
        super::super::blocking(move || {
            let evidence = &core.writers.evidence;
            evidence
                .deletion_authority(|| retirement::before_delete(evidence, &key))
                .map_err(retirement::deletion_error)
        })
        .await?;
        let (exit, launch) = {
            let r = session.lock();
            if r.resuming || r.deleting || r.terminal_finalizing || r.record["exitCode"].is_null() {
                return Err(active());
            }
            (r.exit_tail.clone(), r.launch_tail.clone())
        };
        let _exit = exit.lock().await;
        let record = {
            let mut r = session.lock();
            if r.inputs.cancelled
                || r.resuming
                || r.deleting
                || r.record["exitCode"].is_null()
                || matches!(text(&r.record["executionState"]), "starting" | "active")
            {
                return Err(active());
            }
            r.deleting = true;
            r.record.clone()
        };
        let _deletion = Deleting(session);
        if let Some(e) = self.execution.get() {
            e.retire(&id).await.map_err(rpc)?
        }
        let _launch = launch.lock().await;
        let cleanup = if let Ok(adapter) = self.registry().adapter(text(&record["provider"])) {
            adapter
                .cleanup_launch(&record)
                .await
                .err()
                .map(|e| e.message)
        } else {
            None
        };
        let core = self.owner();
        super::super::blocking(move || {
            let mut writer = core.writers.catalog.lock();
            let current = core.get(&id).map_err(rpc)?;
            let result = retirement::commit_live_delete(
                &core.model(),
                &mut writer,
                &current,
                core.execution.get().is_some(),
                cleanup,
            )?;
            core.forget(&id);
            Ok(result)
        })
        .await
    }
    pub(super) async fn sweep(&self) -> Result<()> {
        let _op = self.operations.read().await;
        if self.closing.load(Ordering::Acquire) {
            return Ok(());
        }
        let core = self.owner();
        let expired = blocking(move || {
            let rows = core.registry().list();
            let at = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
            let mut expired =
                Sessions::retention_candidates(&rows, &core.config["threadRetention"], at)
                    .map_err(store_err)?;
            if !expired.is_empty() {
                let pins = Sessions::retention_pins(core.root()).map_err(store_err)?;
                expired.retain(|id| !pins.contains(id));
            }
            Ok(expired)
        })
        .await?;
        for id in expired {
            let _ = self.delete_owned(id).await;
        }
        Ok(())
    }
}
fn active() -> RpcError {
    RpcError::new(
        "SESSION_STILL_ACTIVE",
        "Stop the agent before deleting its thread",
    )
}
