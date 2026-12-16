use super::*;
use crate::methods::{leases::lifecycle, notify::Feed};

pub(super) fn feed(shared: &Shared) -> Option<Arc<Feed>> {
    shared.coordination.feed.get()?.upgrade()
}

impl<R: Runtime> Orchestrators<R> {
    pub(super) fn removed(&self, binding: &Value) -> Result<(), RpcError> {
        if let Some(feed) = feed(&self.shared) {
            feed.binding_changed(binding, true)?;
            lifecycle::binding_removed(self.shared.clone(), binding)?;
        }
        Ok(())
    }

    pub(super) fn binding_session(
        &self,
        binding: &Value,
        session: Option<&Value>,
    ) -> Result<(), RpcError> {
        if let Some(feed) = feed(&self.shared) {
            feed.binding_changed(binding, false)?;
            lifecycle::binding_session(self.shared.clone(), binding, session)?;
        }
        Ok(())
    }
}

fn queue(sessions: &Sessions) -> Result<Arc<Feed>, RpcError> {
    feed(&sessions.shared).ok_or_else(|| internal("Instruction queue unavailable"))
}

impl LaunchInstructions for Arc<Sessions> {
    fn prepare_launch(
        &self,
        actor: &str,
        target: &Value,
        message: &str,
        id: &str,
        native: bool,
    ) -> Result<(), RpcError> {
        queue(self)?
            .prepare_launch(actor, target, message, id, native)
            .map(drop)
    }
    fn flush(&self, target: &str) -> Result<(), RpcError> {
        queue(self)?.flush_instructions(target).map(drop)
    }
    fn receipt(&self, target: &str, id: &str) -> Result<Option<Value>, RpcError> {
        Ok(queue(self)?
            .mailbox(target)?
            .into_iter()
            .find(|row| row["id"] == id))
    }
}
