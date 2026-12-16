//! Agent method routing. Parsing and projection run off the socket reactor.
pub(super) mod params;

use crate::methods::RequestParams;
use crate::projection::{agents::Agents, context::ReadContext};
use crate::protocol::{MethodResult, RpcError};
use crate::server::MethodRegistry;
use std::sync::Arc;

macro_rules! methods {
    ($($name:literal => $handler:ident),+ $(,)?) => {
        $(
            fn $handler<P: RequestParams + ?Sized>(model: &Agents, params: &P) -> MethodResult {
                let p = params::parse($name, params)?;
                model.$handler(&p)
            }
        )+

        pub fn register(registry: &mut MethodRegistry, ctx: Arc<ReadContext>) {
            register_with_feed(registry, ctx);
        }

        pub fn register_shadow(registry: &mut MethodRegistry, ctx: Arc<ReadContext>) {
            let model = Arc::new(Agents::new(registry.reads(ctx)));
            register_reads(registry, model, true);
        }

        pub fn register_with_feed(
            registry: &mut MethodRegistry,
            ctx: Arc<ReadContext>,
        ) -> Arc<super::notify::Feed> {
            let reads = registry.reads(ctx);
            let model = Arc::new(Agents::new(reads.clone()));
            let feed = super::notify::register(registry, reads, model.clone());
            register_reads(registry, model, false);
            feed
        }

        fn register_reads(registry: &mut MethodRegistry, model: Arc<Agents>, shadow: bool) {
            let handled_by_feed = ["agent.notifications.read", "agent.notifications.peek", "agent.instruction.list"];
            $(
                if shadow || !handled_by_feed.contains(&$name) {
                    let shared = model.clone();
                    registry.register($name, move |_, params: Box<serde_json::value::RawValue>| {
                        let model = shared.clone();
                        async move {
                            tokio::task::spawn_blocking(move || {
                                $handler(&model, params.as_ref()).map(crate::jsjson::Document)
                            }).await.map_err(|e| RpcError::new("INTERNAL_ERROR",e.to_string()))?
                                .map(crate::jsjson::Document::into_value)
                        }
                    });
                }
            )+
        }

        #[cfg(test)]
        fn handler(method: &str) -> Option<fn(&Agents, &serde_json::Value) -> MethodResult> {
            match method {
                $($name => Some($handler),)+
                _ => None,
            }
        }
    };
}

methods! {
    "agent.actor.describe" => describe,
    "agent.instruction.list" => instructions,
    "agent.notifications.peek" => peek,
    "agent.notifications.read" => notifications,
    "agent.orchestrator.inspect" => inspect,
    "agent.scout.read" => scout,
    "agent.strigoi.read" => packet,
    "agent.thread.list" => threads,
    "agent.thread.read" => thread,
    "agent.worker.events" => events,
    "agent.workflow.changes" => changes,
    "agent.workflow.list" => participant_runs,
    "workflow.list" => runs,
    "job.get" => job,
    "job.list" => jobs,
    "job.reportBacks" => reports,
    "control.budget" => budget,
    "control.queue" => queue,
    "control.reconciliation" => reconciliation,
    "strigoi.inspect" => resident,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod parity;

// Registration is synchronous and scoped to this blocking thread. Preserve
// the exclusive catalog writer (including sync proofs and space backoff)
// across startup without a global state-directory map or an extra open.
// RT-SEAM(rt-session): accept the writer directly in the runtime registry
// constructor when the shared router gains its runtime arguments.
thread_local! {
    static STARTUP_CATALOG: std::cell::Cell<Option<crate::store::SessionStore>> = const {std::cell::Cell::new(None)};
}

pub(crate) fn with_startup_catalog(
    catalog: crate::store::SessionStore,
    register: impl FnOnce() -> Result<MethodRegistry, crate::BrokerError>,
) -> Result<MethodRegistry, crate::BrokerError> {
    struct Restore(Option<crate::store::SessionStore>);
    impl Drop for Restore {
        fn drop(&mut self) {
            STARTUP_CATALOG.set(self.0.take());
        }
    }
    let _scope = Restore(STARTUP_CATALOG.replace(Some(catalog)));
    let registry = register()?;
    assert!(
        STARTUP_CATALOG.take().is_none(),
        "writable registry did not claim its catalog"
    );
    Ok(registry)
}

pub(crate) fn register_sessions(
    registry: &mut MethodRegistry,
    sessions: Arc<crate::projection::sessions::Sessions>,
) {
    match STARTUP_CATALOG.take() {
        Some(catalog) => super::sessions::register_loaded_with_catalog(registry, sessions, catalog),
        None => super::sessions::register_loaded(registry, sessions),
    }
}
