//! Single-writer startup and shutdown order from src/broker/main.ts.
mod config;
mod files;
mod url;

use crate::BrokerError;
use crate::paths::AppPaths;
use crate::server::{BrokerServer, MethodRegistry, ShutdownReason};
use files::{BrokerLock, journal};
use serde_json::json;
use tokio::signal::unix::{SignalKind, signal};

pub async fn run_broker(paths: AppPaths) -> Result<(), BrokerError> {
    // Recovery may write before listen. Keep the SQLite transaction through
    // socket removal, including failed startup and shutdown paths.
    let _lock = BrokerLock::acquire(&paths)?;
    let ceiling = config::load(&paths.broker_config_path())?["maxConcurrentWorkers"].as_u64();

    let methods = MethodRegistry::for_state(&paths, ceiling)?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut server = BrokerServer::bind(&paths.broker_socket_path, methods).await?;
    let pid = std::process::id();
    let result: Result<(), BrokerError> = async {
        journal(
            &paths,
            "broker.started",
            json!({
                "socketPath": paths.broker_socket_path.to_string_lossy(), "pid":pid
            }),
        )?;
        let reason = server
            .serve_until(async {
                tokio::select! {
                    _ = interrupt.recv() => ShutdownReason::Sigint,
                    _ = terminate.recv() => ShutdownReason::Sigterm,
                }
            })
            .await?;
        journal(
            &paths,
            "broker.shutdown",
            json!({"reason":reason.as_str(), "pid":pid}),
        )
    }
    .await;
    let close = server.close().await;
    result?;
    Ok(close?)
}
