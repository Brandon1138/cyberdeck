//! Single-writer startup and shutdown order from src/broker/main.ts.
//! --shadow keeps the Phase 1 immutable read path for isolated benchmarks.
mod config;
mod files;
mod git;
mod url;

use crate::{
    BrokerError,
    methods::{activity, leases::workers::watch},
    paths::AppPaths,
    projection::context::ReadContext,
    server::{BrokerServer, MethodRegistry, ShutdownReason},
    store::{
        AgentActivityStore, FleetPreferenceStore, OrchestratorNotificationStore,
        ThreadTranscriptStore,
    },
};
use files::{BrokerLock, journal};
use serde_json::json;
use std::sync::Arc;
use tokio::signal::unix::{SignalKind, signal};

pub fn maintain_coordination(root: &std::path::Path, action: &str) -> Result<(), BrokerError> {
    Ok(crate::store::coordination_write::sqlite::transition(
        root, action,
    )?)
}

pub(crate) fn resolved_config(paths: &AppPaths) -> Result<serde_json::Value, BrokerError> {
    config::load(&paths.broker_config_path())
}

/// Order probes shared with the offline recovery harness.
enum RuntimeStep {
    #[cfg(test)]
    Coordination(Arc<crate::projection::shared::Shared>),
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
    pub(crate) methods: MethodRegistry,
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
        crate::store::coordination_write::sqlite::prepare(root)?;
        OrchestratorNotificationStore::load(root)?;
        // openActivityRecorder is best effort. A corrupt manifest disables the
        // recorder and pin capability without preventing ordinary operations.
        let recorder = AgentActivityStore::open_writable(&paths.activity_directory()).ok();
        ThreadTranscriptStore::writable(root).init()?;
        let config = resolved_config(&paths)?;
        runtime(RuntimeStep::TelemetryAndCapture);
        // Keep a strong owner through registration, including any startup hold.
        let evidence = crate::store::strigoi::StrigoiStore::with_environment(
            root,
            crate::methods::strigoi::Control::startup_environment(root),
        );
        let protection = evidence.startup_evidence(crate::methods::sessions::controller_id);
        let mut catalog = crate::store::SessionStore::new(root);
        let retained = crate::methods::sessions::compact_catalog_on_startup(
            &mut catalog,
            &config["threadRetention"],
            (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64,
            &protection.protected_session_ids,
            protection.skip_destructive_retention,
        )
        .map_err(std::io::Error::other)?;
        runtime(RuntimeStep::Execution);
        let mut methods = MethodRegistry::for_catalog(
            &paths,
            config["maxConcurrentWorkers"].as_u64(),
            Some((catalog, retained.clone())),
            Some(config),
            Some(recorder.into()),
        )?;
        // main.ts treats the entire one-time seed as best effort. Resolution
        // asks git exactly as FleetProjectService.resolve does; completing the
        // migration with no resolver would consume it for TS as well.
        let _ = seed_fleet_projects(root, &retained, git::project_root);

        // WorkerCoordinationRuntime.start first initializes the service. Replay
        // under .lock.sqlite, release, then project before migrating any worker.
        let ctx = Arc::new(ReadContext {
            state_dir: root.clone(),
        });
        let recovered = methods.reads(ctx.clone());
        let state = recovered
            .coordination
            .startup(&recovered)
            .map_err(std::io::Error::other)?;
        #[cfg(test)]
        runtime(RuntimeStep::Coordination(recovered.clone()));
        let mut recorder = recovered
            .coordination
            .activity
            .lock()
            .take()
            .expect("writable recorder");
        recorder.reconcile(&state);
        drop(state);
        // Keep a single recorder through migration, liveness, feed recovery and RPCs.
        activity::register(&mut methods, ctx, recorder, lock.clone());
        let rpc = |e: crate::protocol::RpcError| std::io::Error::other(e.message);
        crate::methods::leases::run_startup_migration_on(recovered.clone(), &retained)
            .map_err(rpc)?;
        crate::methods::leases::lifecycle::observe_recovered(recovered.clone()).map_err(rpc)?;
        // The registry feed shares the inbox, transcripts, authority, relevance
        // and resident admission barrier with all writers.
        // p2-notify (main.ts:367-375): recover launch receipts, start the feed
        // (producer catch-up, attention reconciliation, scheduling, notice.json),
        // then recover pending instructions.
        if let Some(feed) = methods.feed.clone() {
            feed.quiesce();
            feed.recover_launch_instructions().map_err(rpc)?;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                feed.start(handle).map_err(rpc)?;
            }
            if let Some(core) = methods.sessions() {
                watch::start(recovered, core, &feed).map_err(rpc)?;
            }
            feed.recover_pending_instructions().map_err(rpc)?;
            if let Some(matters) = &methods.matters
                && let Ok(handle) = tokio::runtime::Handle::try_current()
            {
                crate::methods::matters::start(matters, &handle);
            }
        }
        runtime(RuntimeStep::AttachBindings);
        if let Some(feed) = &methods.feed {
            feed.start_control().map_err(rpc)?;
        }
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
        started(
            &self.paths,
            self.lock.is_some(),
            self.methods.feed.as_deref(),
        )
    }
    pub fn shutdown(&self, reason: ShutdownReason) -> Result<(), BrokerError> {
        // Nothing may queue a message once the feed starts stopping.
        if let Some(matters) = &self.methods.matters {
            matters.stop();
        }
        // Budget watcher closes before the feed stops (rt-agents ordering).
        let feed = self.methods.feed.as_ref().map(|feed| {
            watch::close(feed);
            feed.shutdown(reason.as_str())
        });
        let execution = self.methods.execution();
        if let Some(exec) = &execution {
            futures::executor::block_on(exec.executions.close_admission());
        }
        let stopped = self.methods.sessions().map(|core| core.shutdown_blocking());
        // Session-update liveness flushes after stopAll emitted its exits.
        let flushed = self.methods.feed.as_ref().map(|feed| watch::flush(feed));
        if let Some(exec) = execution {
            futures::executor::block_on(exec.close());
        }
        feed.transpose()
            .map_err(|e| std::io::Error::other(e.message))?;
        stopped.transpose()?;
        flushed.transpose()?;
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
        let matters = methods.matters.clone();
        let sessions = methods.sessions();
        let execution = methods.execution();
        let drain = async |reason: &'static str| -> Result<(), BrokerError> {
            // Complete every cleanup step even if a prior journal operation fails.
            if let Some(matters) = matters.clone() {
                let _ = crate::server::writers::spawn(move || matters.stop()).await;
            }
            let stopped = if let Some(feed) = feed.clone() {
                crate::server::writers::spawn(move || {
                    watch::close(&feed);
                    feed.shutdown(reason)
                })
                .await
                .map_err(std::io::Error::other)
                .and_then(|result| result.map_err(|e| std::io::Error::other(e.message)))
            } else {
                Ok(())
            };
            if let Some(exec) = &execution {
                exec.executions.close_admission().await;
            }
            let settled = if let Some(core) = &sessions {
                core.shutdown().await.map_err(std::io::Error::other)
            } else {
                Ok(())
            };
            let flushed = if let Some(feed) = feed.clone() {
                crate::server::writers::spawn(move || watch::flush(&feed))
                    .await
                    .map_err(std::io::Error::other)
                    .and_then(|result| result)
            } else {
                Ok(())
            };
            if let Some(exec) = &execution {
                exec.close().await;
            }
            stopped?;
            settled?;
            flushed?;
            Ok(())
        };
        let mut server = match bind(&paths.broker_socket_path, methods).await {
            Ok(server) => server,
            Err(error) => {
                let _ = drain("shutdown").await;
                crate::server::writers::drained().await;
                return Err(error);
            }
        };
        let result = async {
            started(&paths, lock.is_some(), feed.as_deref())?;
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
            Ok::<_, BrokerError>(reason)
        }
        .await;
        let cleanup = drain(result.as_ref().map_or("shutdown", |reason| reason.as_str())).await;
        let result = async {
            let reason = result?;
            cleanup?;
            crate::server::writers::spawn({
                let paths = paths.clone();
                let writable = lock.is_some();
                move || shutdown(&paths, writable, reason, offline)
            })
            .await
            .map_err(std::io::Error::other)?
        }
        .await;
        let close = server.close().await;
        // close() aborts connection tasks after its drain limit, but a blocking
        // writer that already started keeps running. Hold the lock until every
        // tracked writer finishes so a replacement broker never shares the state.
        crate::server::writers::drained().await;
        drop(feed);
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

fn started(
    paths: &AppPaths,
    writable: bool,
    feed: Option<&crate::methods::notify::Feed>,
) -> Result<(), BrokerError> {
    if writable {
        journal(
            paths,
            "broker.started",
            json!({"socketPath":paths.broker_socket_path.to_string_lossy(),"pid":std::process::id()}),
        )?;
        if let Some(feed) = feed {
            feed.start_resident();
        }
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
    runtime(RuntimeStep::StopSessions);
    runtime(RuntimeStep::FlushTelemetry);
    journal(
        paths,
        "broker.shutdown",
        json!({"reason":reason.as_str(),"pid":std::process::id()}),
    )
}

pub async fn run_broker(paths: AppPaths) -> Result<(), BrokerError> {
    tokio::task::spawn_blocking(move || Startup::recover(paths))
        .await
        .map_err(std::io::Error::other)??
        .listen(BrokerServer::bind)
        .await
}

pub async fn run_shadow(paths: AppPaths) -> Result<(), BrokerError> {
    Startup::shadow(paths)?.listen(BrokerServer::bind).await
}

#[cfg(test)]
mod startup_tests;

#[cfg(test)]
mod resident_tests;
