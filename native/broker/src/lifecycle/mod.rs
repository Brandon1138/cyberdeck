//! Single-writer startup and shutdown order from src/broker/main.ts.
//! --shadow keeps the Phase 1 immutable read path for isolated benchmarks.
mod config;
mod files;
mod git;
mod url;

use crate::{
    BrokerError,
    methods::activity,
    paths::AppPaths,
    projection::context::ReadContext,
    server::{BrokerServer, MethodRegistry, ShutdownReason},
    store::{
        AgentActivityStore, FleetPreferenceStore, OrchestratorNotificationStore,
        ThreadTranscriptStore, WorkerCoordinationStore, execution_id,
    },
};
use files::{BrokerLock, journal};
use serde_json::json;
use std::sync::Arc;
use tokio::signal::unix::{SignalKind, signal};

/// Phase 3 runtime work is deliberately absent during offline recovery.
#[derive(Clone, Copy)]
enum RuntimeStep {
    TelemetryAndCapture,
    Execution,
    AttachBindings,
    StopSessions,
    FlushTelemetry,
}
fn offline(_: RuntimeStep) {}

/// Startup is separable from listen for the parity oracle. Keep this owner
/// through server.close(), including failed bind and failed started-event paths.
pub struct Startup {
    paths: AppPaths,
    methods: MethodRegistry,
    lock: Option<Arc<BrokerLock>>,
}

impl Startup {
    pub fn recover(paths: AppPaths) -> Result<Self, BrokerError> {
        Self::with_runtime(paths, offline)
    }
    fn with_runtime(
        paths: AppPaths,
        mut runtime: impl FnMut(RuntimeStep),
    ) -> Result<Self, BrokerError> {
        let lock = Arc::new(BrokerLock::acquire(&paths)?);
        let root = &paths.app_state_directory;
        OrchestratorNotificationStore::load(root)?;
        // openActivityRecorder is best effort. A corrupt manifest disables the
        // recorder and pin capability without preventing ordinary operations.
        let mut recorder = AgentActivityStore::open_writable(&paths.activity_directory()).ok();
        ThreadTranscriptStore::writable(root).init()?;
        let config = config::load(&paths.broker_config_path())?;
        runtime(RuntimeStep::TelemetryAndCapture);
        // Keep a strong owner through registration, including any startup hold.
        let evidence = crate::store::strigoi::StrigoiStore::new(root);
        let protection = evidence.startup_evidence(crate::methods::sessions::controller_id);
        let retained = {
            let mut catalog = crate::store::SessionStore::new(root);
            let retained = crate::methods::sessions::compact_catalog_on_startup(
                &mut catalog,
                &config["threadRetention"],
                (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64,
                &protection.protected_session_ids,
                protection.skip_destructive_retention,
            )
            .map_err(std::io::Error::other)?;
            crate::methods::sessions::recover_catalog_on_startup(&mut catalog, &retained)
                .map_err(std::io::Error::other)?;
            retained
        };
        execution_id::open(root)?;
        runtime(RuntimeStep::Execution);
        let mut methods =
            MethodRegistry::for_state_mode(&paths, config["maxConcurrentWorkers"].as_u64(), true)?;
        // main.ts treats the entire one-time seed as best effort. Resolution
        // asks git exactly as FleetProjectService.resolve does; completing the
        // migration with no resolver would consume it for TS as well.
        let _ = seed_fleet_projects(root, &retained, git::project_root);

        // WorkerCoordinationRuntime.start first initializes the service. Replay
        // under .lock.sqlite, release, then project before migrating any worker.
        // P2-MERGE(p2-coord): include maybeCheckpoint under the load lock.
        let mut uri_gap = false;
        let state = WorkerCoordinationStore::new(root).load_for_activity()?;
        if let Some(writer) = &mut recorder {
            writer.reconcile_startup(&state, &mut uri_gap);
        }
        drop(state);
        // Only migration sees the original retained records. Session liveness
        // needs the recovered exit codes already available in the registry.
        let sessions = retained;
        // Migration and the liveness pass share the registry's writer session,
        // so the journal is replayed (and a checkpoint considered) once.
        let recovered = methods.reads(Arc::new(ReadContext {
            state_dir: root.clone(),
        }));
        let migration =
            crate::methods::leases::run_startup_migration_on(recovered.clone(), &sessions)
                .map_err(|e| std::io::Error::other(e.message))?;
        // A no-op migration has no new transactions to project. Replaying a
        // failed snapshot twice would publish two unkeyed gaps for one load.
        if migration["migrated"].as_u64().unwrap_or_default() > 0
            && let Some(writer) = &mut recorder
        {
            let state = WorkerCoordinationStore::new(root).load_for_activity()?;
            writer.reconcile_startup(&state, &mut uri_gap);
        }
        crate::methods::leases::lifecycle::observe_recovered(recovered)
            .map_err(|e| std::io::Error::other(e.message))?;
        // P2-MERGE(p2-orch): attach relevance, start orchestrator liveness with
        // registry + coordination + credential custody before attention recovery.
        // P2-MERGE(p2-notify): create attention from inbox, bindings and transcripts.
        // P2-MERGE(p2-strigoi): compose production Strigoi before queue.start().
        // p2-notify (main.ts:367-375): recover launch receipts, start the feed
        // (producer catch-up, attention reconciliation, scheduling, notice.json),
        // then recover pending instructions.
        // P2-MERGE(p2-jobs): worker budgets start between feed.start and pending recovery.
        if let Some(feed) = methods.feed.clone() {
            let rpc = |e: crate::protocol::RpcError| std::io::Error::other(e.message);
            feed.recover_launch_instructions().map_err(rpc)?;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                feed.start(handle).map_err(rpc)?;
            }
            feed.recover_pending_instructions().map_err(rpc)?;
        }
        runtime(RuntimeStep::AttachBindings);
        // P2-MERGE(p2-jobs): start control plane recovery and reconciliation
        // before opening admission and binding the socket.
        activity::register(
            &mut methods,
            Arc::new(ReadContext {
                state_dir: root.clone(),
            }),
            recorder,
            lock.clone(),
        );
        Ok(Self {
            paths,
            methods,
            lock: Some(lock),
        })
    }

    pub fn shadow(paths: AppPaths) -> Result<Self, BrokerError> {
        let ceiling = config::load(&paths.broker_config_path())?["maxConcurrentWorkers"].as_u64();
        let methods = MethodRegistry::for_state(&paths, ceiling)?;
        Ok(Self {
            paths,
            methods,
            lock: None,
        })
    }

    pub fn started(&self) -> Result<(), BrokerError> {
        started(&self.paths, self.lock.is_some())
    }
    pub fn shutdown(&self, reason: ShutdownReason) -> Result<(), BrokerError> {
        shutdown(&self.paths, self.lock.is_some(), reason, offline)
    }

    async fn listen(
        self,
        bind: impl AsyncFnOnce(&std::path::Path, MethodRegistry) -> Result<BrokerServer, BrokerError>,
    ) -> Result<(), BrokerError> {
        let Self {
            paths,
            methods,
            lock,
        } = self;
        let feed = methods.feed.clone();
        let mut server = bind(&paths.broker_socket_path, methods).await?;
        let result = async {
            started(&paths, lock.is_some())?;
            // Keep default signal behavior through listen, the started event
            // and Strigoi startup. Setup errors still go through server.close().
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut terminate = signal(SignalKind::terminate())?;
            let reason = server
                .serve_until(async {
                    tokio::select! {
                        _=interrupt.recv()=>ShutdownReason::Sigint,
                        _=terminate.recv()=>ShutdownReason::Sigterm,
                    }
                })
                .await?;
            // Feed timers stop before the stop event and lock release (main.ts order).
            if let Some(feed) = &feed {
                feed.stop().map_err(|e| std::io::Error::other(e.message))?;
            }
            shutdown(&paths, lock.is_some(), reason, offline)
        }
        .await;
        // P2-MERGE(p2-notify): close instruction store on close before unlock.
        let close = server.close().await;
        // close() aborts connection tasks after its drain limit, but a blocking
        // writer that already started keeps running. Hold the lock until every
        // tracked writer finishes so a replacement broker never shares the state.
        crate::server::writers::drained().await;
        drop(lock);
        result?;
        Ok(close?)
    }
}

fn seed_fleet_projects(
    root: &std::path::Path,
    sessions: &[serde_json::Value],
    mut resolve: impl FnMut(&str) -> Option<String>,
) -> crate::store::Result<()> {
    let mut store = FleetPreferenceStore::new(root);
    let mut preferences = store.load()?;
    if preferences.migrated {
        return Ok(());
    }
    let mut seen = std::collections::HashSet::new();
    for cwd in sessions.iter().filter_map(|s| s["cwd"].as_str()) {
        if cwd.is_empty() || cwd.split('/').any(|p| p == ".git") || !seen.insert(cwd) {
            continue;
        }
        if let Some(project) = resolve(cwd)
            && !preferences.projects.contains_key(&project)
        {
            store.set_project(&project, true)?;
            preferences.projects.insert(project, true);
        }
    }
    store.complete_project_migration()
}

fn started(paths: &AppPaths, writable: bool) -> Result<(), BrokerError> {
    if writable {
        journal(
            paths,
            "broker.started",
            json!({"socketPath":paths.broker_socket_path.to_string_lossy(),"pid":std::process::id()}),
        )?;
        // P2-MERGE(p2-strigoi): start only after the started event succeeds.
    }
    Ok(())
}

fn shutdown(
    paths: &AppPaths,
    writable: bool,
    reason: ShutdownReason,
    mut runtime: impl FnMut(RuntimeStep),
) -> Result<(), BrokerError> {
    if !writable {
        return Ok(());
    }
    // P2-MERGE(p2-strigoi): dispose before closing job admission.
    // P2-MERGE(p2-jobs): shutdown(reason) drains and persists in-flight jobs.
    // P2-MERGE(p2-notify): close worker control, budgets, feed and queue.
    runtime(RuntimeStep::StopSessions);
    // P2-MERGE(p2-orch): flush and dispose liveness after registry.stopAll.
    runtime(RuntimeStep::FlushTelemetry);
    journal(
        paths,
        "broker.shutdown",
        json!({"reason":reason.as_str(),"pid":std::process::id()}),
    )
}

pub async fn run_broker(paths: AppPaths) -> Result<(), BrokerError> {
    Startup::recover(paths)?.listen(BrokerServer::bind).await
}

pub async fn run_shadow(paths: AppPaths) -> Result<(), BrokerError> {
    Startup::shadow(paths)?.listen(BrokerServer::bind).await
}

#[cfg(test)]
mod startup_tests;
