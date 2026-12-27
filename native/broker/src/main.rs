mod allocator;

#[global_allocator]
static ALLOCATOR: allocator::Heap = allocator::Heap;

use anyhow::{Context, Result};
use clap::Parser;
use cyberdeck_broker::{
    lifecycle::{run_broker, run_shadow},
    paths::AppPaths,
};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Cyberdeck broker")]
struct Args {
    /// Report selected-store support without resolving or opening any state.
    #[arg(long, exclusive = true)]
    coordination_store_version: bool,
    /// Offline worker coordination maintenance. Requires a stopped broker and explicit private state root.
    #[arg(long, requires = "state_dir", conflicts_with_all = ["socket_path","shadow","resident_supervisor","version"],
        value_parser = ["shadow","off","verify","activate","downgrade","recover"])]
    coordination_store: Option<String>,
    #[arg(short = 'V', long)]
    version: bool,
    #[arg(long, hide = true)]
    resident_supervisor: bool,
    /// Phase 1 shadow on an immutable copy. No lock, recovery writes, pins or events.
    #[arg(long)]
    shadow: bool,
    /// Explicit socket for an isolated broker (changing HOME alone does not isolate it).
    #[arg(long, alias = "socket")]
    socket_path: Option<PathBuf>,
    /// Explicit state root, corresponding to the second argument of TS runBroker.
    #[arg(long, alias = "state-directory")]
    state_dir: Option<PathBuf>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.coordination_store_version {
        println!("cyberdeck-coordination-sqlite-v1");
        return Ok(());
    }
    if args.resident_supervisor {
        return cyberdeck_broker::runtime::process::resident::run().await;
    }
    if args.version {
        let package: serde_json::Value =
            cyberdeck_broker::jsjson::parse(include_str!("../../../package.json"))?;
        let version = package["version"]
            .as_str()
            .filter(|v| !v.is_empty())
            .context("package.json must declare a non-empty version")?;
        println!("{version}");
        return Ok(());
    }

    if let Some(action) = args.coordination_store {
        let root = args
            .state_dir
            .context("An explicit state directory is required")?;
        anyhow::ensure!(
            root.is_absolute(),
            "An absolute state directory is required"
        );
        cyberdeck_broker::lifecycle::maintain_coordination(&root, &action)?;
        println!("Coordination store {action} completed");
        return Ok(());
    }
    let mut paths = AppPaths::from_env()?;
    if let Some(socket) = args.socket_path {
        paths.broker_socket_path = socket;
    }
    if let Some(state) = args.state_dir {
        paths.app_state_directory = state;
    }
    // As with node main.js, detached stdout/stderr are already redirected to
    // the private broker.log by startDetachedBroker. Foreground errors use stderr.
    if args.shadow {
        run_shadow(paths).await?;
    } else {
        run_broker(paths).await?;
    }
    Ok(())
}
