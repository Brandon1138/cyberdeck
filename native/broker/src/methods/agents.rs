//! R3b read-only requests. Parsing and projection run off the socket reactor.
mod params;

use crate::projection::{agents::Agents, context::ReadContext};
use crate::protocol::{MethodResult, RpcError};
use crate::server::MethodRegistry;
use serde::Serialize;
use std::sync::Arc;

// The pre-fix spine supplies Value. R1's new spine supplies Box<RawValue>.
// Serialize lets these same handlers take &RawValue directly on the new spine.
// serde_json's RawValue serializer parses the fragment into a Value exactly once.
macro_rules! methods {
    ($($name:literal => $handler:ident),+ $(,)?) => {
        $(
            fn $handler<P: Serialize + ?Sized>(model: &Agents, params: &P) -> MethodResult {
                let p = params::parse($name, params)?;
                model.$handler(&p)
            }
        )+

        pub fn register(registry: &mut MethodRegistry, ctx: Arc<ReadContext>) {
            let model = Arc::new(Agents::new(ctx));
            $(
                let shared = model.clone();
                registry.register($name, move |_, params| {
                    let model = shared.clone();
                    async move {
                        tokio::task::spawn_blocking(move || $handler(&model, &params)).await
                            .map_err(|e| RpcError::new("INTERNAL_ERROR",e.to_string()))?
                    }
                });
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
