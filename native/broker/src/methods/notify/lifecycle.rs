use super::*;

impl Feed {
    pub(crate) fn quiesce(&self) {
        if let Some(control) = self.resident.get().and_then(std::sync::Weak::upgrade) {
            control.quiesce();
        }
    }

    pub(crate) fn start_control(&self) -> Result<()> {
        if let Some(control) = self.control.get().and_then(std::sync::Weak::upgrade) {
            control.start()?;
        }
        Ok(())
    }

    pub(crate) fn start_resident(&self) {
        if let Some(control) = self.resident.get().and_then(std::sync::Weak::upgrade) {
            control.start();
        }
    }

    pub(crate) fn shutdown(&self, reason: &str) -> Result<()> {
        if let Some(control) = self.resident.get().and_then(std::sync::Weak::upgrade) {
            control.dispose();
        }
        if let Some(control) = self.control.get().and_then(std::sync::Weak::upgrade) {
            control.shutdown(reason);
        }
        self.stop()
    }
}

pub(crate) fn register(
    registry: &mut MethodRegistry,
    shared: Arc<Shared>,
    _reads: Arc<crate::projection::agents::Agents>,
    runtime: Option<Arc<dyn Runtime>>,
) -> Arc<Feed> {
    let model = Arc::new(Agents::new(shared.clone()));
    let feed = Arc::new(Feed::new(
        shared.clone(),
        model,
        Arc::new(System),
        runtime.unwrap_or_else(|| Arc::new(System)),
    ));
    let _ = shared.coordination.feed.set(Arc::downgrade(&feed));
    for name in [
        "agent.notifications.read",
        "agent.notifications.peek",
        "agent.notifications.configure",
        "agent.notifications.notice",
        "agent.attention.arm",
        "agent.attention.cancel",
        "agent.worker.wait",
        "fleet.instruction.withdraw",
        "agent.instruction.list",
    ] {
        let service = feed.clone();
        registry.register(name, move |_, params| {
            service.clone().dispatch(name, params)
        });
    }
    // The instruction list is a pure fold of instructions.jsonl (no admission).
    // An unchanged small reply skips the blocking pool and the authority gate.
    let journal = shared
        .ctx
        .state_dir
        .join("orchestration/instructions.jsonl");
    crate::methods::health::cache_read(registry, "agent.instruction.list", move || {
        crate::store::lines::stamp(&journal)
    });
    feed
}
