//! Agent method routing. Parsing and projection run off the socket reactor.
pub(crate) mod catalog;
mod descriptor;
pub(crate) mod launch;
pub(crate) mod live;
mod modal;
pub(super) mod params;
pub(crate) mod policy;
mod validator;
mod workspace;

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

        pub fn register_with_feed(registry: &mut MethodRegistry, ctx: Arc<ReadContext>)->Arc<super::notify::Feed>{
            register_runtime(registry, ctx, None)
        }

        pub(crate) fn register_runtime(
            registry: &mut MethodRegistry,
            ctx: Arc<ReadContext>,
            runtime: Option<Arc<dyn super::notify::Runtime>>,
        ) -> Arc<super::notify::Feed> {
            let reads = registry.reads(ctx);
            let model = Arc::new(Agents::new(reads.clone()));
            let feed = super::notify::register(registry, reads, model.clone(), runtime);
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

#[cfg(test)]
mod runtime_tests;
