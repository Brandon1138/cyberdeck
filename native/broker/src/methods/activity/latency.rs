//! Opt-in dispatch benchmark. Set PERF_READS_COPY to the temporary directory
//! containing a private copy of the migrated default fixture's home.
use super::*;
use crate::{
    paths::AppPaths,
    protocol::{ClientFrame, RequestFrame, ServerFrame, encode_frame},
    server::Connection,
};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Instant;

fn quantiles(mut samples: Vec<f64>) -> String {
    samples.sort_by(f64::total_cmp);
    let at = |pct: usize| samples[(samples.len() * pct).div_ceil(100) - 1];
    format!("{:.6}/{:.6}", at(50), at(99))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a private worktree copy of the default migrated seed"]
async fn perf_reads_dispatch() {
    let target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../target")
        .canonicalize()
        .unwrap();
    let copy = std::path::PathBuf::from(std::env::var_os("PERF_READS_COPY").unwrap())
        .canonicalize()
        .unwrap();
    assert_eq!(copy.parent(), Some(target.as_path()));
    let root = copy.join("home/Library/Application Support/Cyberdeck");
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(
        root.join("activity").canonicalize().unwrap(),
        root.join("activity")
    );
    let paths = AppPaths {
        app_state_directory: root.clone(),
        broker_socket_path: copy.join("unused"),
    };
    let mut registry = MethodRegistry::for_state_mode(&paths, None, true).unwrap();
    let store = AgentActivityStore::open_writable(&paths.activity_directory()).unwrap();
    assert!(store.health().unwrap()["retained"].as_u64().unwrap() > 200_000);
    register(
        &mut registry,
        Arc::new(ReadContext { state_dir: root }),
        Some(store),
        Arc::new(()),
    );
    let (conn, _rx) = Connection::new();
    let actor = json!({"actorSessionId":"00000000-0000-4000-8000-000000000000"});
    let worker = json!({"sessionId":"00000000-0000-4000-8000-000000000002"});
    let run = json!({"runId":"00000000-0000-4000-8009-000000000001"});
    let empty = json!({});
    const N: usize = 200;
    eprintln!("method dispatch_ms_p50/p99 incl_encode_discard_ms_p50/p99 bytes warm_sha256");
    for (name, params) in [
        ("broker.status", &empty),
        ("session.launchRecord", &worker),
        ("agent.workflow.list", &actor),
        ("workflow.list", &empty),
        ("execution.health", &empty),
        ("telemetry.health", &empty),
        ("job.list", &empty),
        ("job.reportBacks", &empty),
        ("control.queue", &empty),
        ("control.budget", &empty),
        ("control.reconciliation", &empty),
        ("activity.read", &run),
        ("activity.health", &empty),
        ("activity.readSession", &worker),
        ("thread.list", &empty),
        ("session.list", &empty),
    ] {
        let raw = RawValue::from_string(jsjson::stringify(params).unwrap()).unwrap();
        let mut dispatch = Vec::with_capacity(N);
        let mut total = Vec::with_capacity(N);
        let mut fingerprint = String::new();
        for i in 0..=N {
            let frame = ClientFrame::Request(RequestFrame {
                id: 1,
                method: name.into(),
                params: raw.clone(),
            });
            let start = Instant::now();
            let reply = registry.dispatch(&conn, frame).await;
            let elapsed = start.elapsed().as_secs_f64() * 1000.;
            let bytes = encode_frame(&reply).unwrap();
            let ServerFrame::Response { outcome, .. } = reply else {
                panic!("{name}")
            };
            let value = outcome.unwrap();
            if i == 0 {
                if matches!(name, "thread.list" | "session.list") {
                    let rows = value.as_array().unwrap();
                    assert_eq!(rows.len(), 600);
                    assert!(rows.iter().any(|r| r["id"] == worker["sessionId"]));
                }
                fingerprint = format!("{} {:x}", bytes.len(), Sha256::digest(&bytes));
            }
            jsjson::discard(value);
            drop(bytes);
            if i > 0 {
                dispatch.push(elapsed);
                total.push(start.elapsed().as_secs_f64() * 1000.);
            }
        }
        eprintln!(
            "{name} {} {} {fingerprint}",
            quantiles(dispatch),
            quantiles(total)
        );
    }
}
