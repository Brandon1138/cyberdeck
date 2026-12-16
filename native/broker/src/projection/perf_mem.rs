//! Run each ignored lib test alone in release mode. PERF_MEM_HOME must point
//! at a disposable B1 default home copy under this worktree's native/target.
//! PERF_MEM_SECONDS sets the mixed run duration (30 for the host workload).
//! peak_live_heap skips startup. recovery::recovered_load includes writable
//! recovery and timers. Neither binds a socket. Rust counters exclude SQLite/C
//! allocations, stack and allocator slack.
#[cfg(target_os = "macos")]
mod recovery;

#[path = "../allocator.rs"]
mod allocator;
use allocator::Heap;

use super::context::ReadContext;
use crate::{
    jsjson,
    methods::activity,
    paths::resolve_app_paths,
    protocol::{ClientFrame, RequestFrame, ServerFrame, encode_frame},
    server::{Connection, MethodRegistry},
    store::AgentActivityStore,
};
use std::{
    alloc::{GlobalAlloc, Layout},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{sync::Barrier, task::JoinSet};

struct Counting;
#[global_allocator]
static ALLOC: Counting = Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static BLOCKS: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn add(n: usize) {
    let live = LIVE.fetch_add(n, Relaxed) + n;
    if live > PEAK.load(Relaxed) {
        PEAK.fetch_max(live, Relaxed);
    }
}

// SAFETY: Delegate unchanged to the chosen heap, without allocating or unwinding
// in the counters. A failed allocation/reallocation leaves LIVE unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: layout comes directly from GlobalAlloc's caller.
        let ptr = unsafe { Heap.alloc(layout) };
        if !ptr.is_null() {
            BLOCKS.fetch_add(1, Relaxed);
            add(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        BLOCKS.fetch_sub(1, Relaxed);
        LIVE.fetch_sub(layout.size(), Relaxed);
        // SAFETY: same allocator and layout as the original allocation.
        unsafe { Heap.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: Heap owns ptr, and layout and size are passed through.
        let ptr = unsafe { Heap.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            if size > layout.size() {
                add(size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - size, Relaxed);
            }
        }
        ptr
    }
}

const CLIENTS: usize = 16;
const MIX: &[&str] = &[
    "broker.status",
    "thread.list",
    "session.list",
    "fleet.snapshot",
    "agent.thread.list",
    "agent.worker.events",
    "agent.notifications.read",
];
const EXTRA: &[&str] = &[
    "local.worker.v1.snapshot",
    "activity.readSession",
    "activity.read",
    "activity.health",
];
const WORKER: &str = "00000000-0000-4000-8000-000000000002";

fn request(method: &str) -> ClientFrame {
    let params = match method {
        "agent.thread.list" | "agent.notifications.read" => {
            r#"{"actorSessionId":"00000000-0000-4000-8000-000000000000"}"#
        }
        "agent.worker.events" => {
            r#"{"actorSessionId":"00000000-0000-4000-8000-000000000000","view":"all"}"#
        }
        "activity.readSession" => r#"{"sessionId":"00000000-0000-4000-8000-000000000002"}"#,
        "activity.read" => r#"{"runId":"00000000-0000-4000-8009-000000000001"}"#,
        "local.worker.v1.snapshot" => r#"{"schemaVersion":1}"#,
        _ => "{}",
    };
    ClientFrame::Request(RequestFrame {
        id: 1,
        method: method.into(),
        params: jsjson::raw(params).unwrap(),
    })
}

fn check_fixture(method: &str, bytes: &[u8]) {
    let frame = jsjson::parse_slice(bytes).unwrap();
    let result = &frame["result"];
    assert_eq!(frame["ok"], true, "{method}");
    match method {
        "thread.list" | "session.list" => {
            use sha2::{Digest, Sha256};
            let rows = result.as_array().unwrap();
            assert_eq!(rows.len(), 600);
            assert!(rows.iter().any(|r| r["id"] == WORKER));
            // Node encodeFrame on the migrated B1 default seed, including LF.
            assert_eq!(
                hex::encode(Sha256::digest(bytes)),
                "74d8477040e8b88df79a8a9fa938fa28d0a9f286c675b81d08ff6ec9f77dc86a"
            );
        }
        "fleet.snapshot" => {
            assert_eq!(result["snapshot"]["threads"].as_array().unwrap().len(), 600)
        }
        "agent.thread.list" => assert_eq!(result["total"], 599),
        "agent.worker.events" => assert!(!result["events"].as_array().unwrap().is_empty()),
        "agent.notifications.read" => assert!(result["notifications"].is_array()),
        _ => {}
    }
    jsjson::discard(frame);
}

async fn call(registry: &MethodRegistry, client: &Connection, method: &str) -> Vec<u8> {
    let reply = registry.dispatch(client, request(method)).await;
    if let ServerFrame::Response {
        outcome: Err(e), ..
    } = &reply
    {
        panic!("{method}: {e:?}");
    }
    // Same ownership boundary as server/connection.rs::write.
    let bytes = encode_frame(&reply).unwrap();
    if let ServerFrame::Response {
        outcome: Ok(value), ..
    } = reply
    {
        jsjson::discard(value);
    }
    bytes
}

fn start() -> usize {
    let live = LIVE.load(Relaxed);
    PEAK.store(live, Relaxed);
    live
}

// Supplemental process high water (cumulative, including setup). Unlike
// PEAK it cannot be reset between methods and is not the B1 load sampler.
fn max_rss() -> i64 {
    let mut usage = std::mem::MaybeUninit::uninit();
    // SAFETY: getrusage writes a complete rusage on success.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
        0
    );
    // SAFETY: the successful call above initialized usage.
    let rss = unsafe { usage.assume_init() }.ru_maxrss;
    if cfg!(target_os = "macos") {
        rss
    } else {
        rss * 1024
    }
}

fn report(method: &str, base: usize, calls: usize, wire: usize, elapsed: Duration) {
    let peak = PEAK.load(Relaxed);
    eprintln!(
        "{method} base={base} peak={peak} extra={} calls={calls} wire={wire} ms={} max_rss={}",
        peak.saturating_sub(base),
        elapsed.as_millis(),
        max_rss()
    );
}

async fn measure(
    registry: &Arc<MethodRegistry>,
    clients: &[Connection],
    method: Option<&'static str>,
) {
    let barrier = Arc::new(Barrier::new(CLIENTS + 1));
    let issued = Arc::new(AtomicUsize::new(0));
    let duration =
        Duration::from_secs(std::env::var("PERF_MEM_SECONDS").map_or(5, |s| s.parse().unwrap()));
    let mut tasks = JoinSet::new();
    for client in clients {
        let client = client.clone();
        let registry = registry.clone();
        let issued = issued.clone();
        let ready = barrier.clone();
        tasks.spawn(async move {
            ready.wait().await;
            if let Some(method) = method {
                // All 16 encoded frames can be outstanding on slow writes.
                return call(&registry, &client, method).await;
            }
            // B1 uses a single global round robin and one in flight per client.
            let end = Instant::now() + duration;
            while Instant::now() < end {
                let index = issued.fetch_add(1, Relaxed) % MIX.len();
                let bytes = call(&registry, &client, MIX[index]).await;
                tokio::task::yield_now().await;
                drop(bytes);
            }
            Vec::new()
        });
    }
    let base = start();
    let begun = Instant::now();
    barrier.wait().await;
    let frames = tasks.join_all().await;
    let calls = if method.is_some() {
        CLIENTS
    } else {
        issued.load(Relaxed)
    };
    report(
        method.unwrap_or("mix"),
        base,
        calls,
        frames[0].len(),
        begun.elapsed(),
    );
}

fn fixture() -> (crate::paths::AppPaths, PathBuf) {
    let target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../target")
        .canonicalize()
        .unwrap();
    let home = PathBuf::from(std::env::var_os("PERF_MEM_HOME").expect("PERF_MEM_HOME"))
        .canonicalize()
        .unwrap();
    assert!(home.starts_with(&target) && home != target);
    let paths = resolve_app_paths(std::env::consts::OS, &home, None, None);
    let root = paths.app_state_directory.canonicalize().unwrap();
    assert!(root.starts_with(&home) && root.join("sessions/catalog.jsonl").is_file());
    (paths, root)
}

// Like main.rs, poll connections on a single reactor with a blocking pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[ignore = "requires a disposable copy of the migrated B1 default seed and an isolated test process"]
async fn peak_live_heap() {
    let (paths, root) = fixture();
    let mut registry = MethodRegistry::for_state_mode(&paths, None, true).unwrap();
    let store = AgentActivityStore::open_writable(&paths.activity_directory()).unwrap();
    activity::register(
        &mut registry,
        Arc::new(ReadContext { state_dir: root }),
        Some(store),
        Arc::new(()),
    );
    let registry = Arc::new(registry);
    let (clients, _receivers): (Vec<_>, Vec<_>) = (0..CLIENTS).map(|_| Connection::new()).unzip();
    for &method in MIX.iter().chain(EXTRA) {
        let now = Instant::now();
        let base = start();
        let bytes = call(&registry, &clients[0], method).await;
        report(
            &format!("first/{method}"),
            base,
            1,
            bytes.len(),
            now.elapsed(),
        );
        eprintln!("frame capacity={}", bytes.capacity());
        check_fixture(method, &bytes);
    }
    measure(&registry, &clients, None).await;
    for &method in MIX.iter().chain(EXTRA) {
        measure(&registry, &clients, Some(method)).await;
    }
}

// Generated by encodeFrame({type:"response",id:1,ok:true,result}) after
// invoking each TS sessionMethods list handler on a SessionCatalog populated
// from tests/fixtures/store/ts/expected.json. Includes a lone surrogate.
#[tokio::test]
async fn catalog_frames_match_node_and_snapshots_pin_their_generation() {
    use crate::{methods::sessions::register_loaded_shadow, projection::sessions::Sessions};
    use sha2::{Digest, Sha256};

    let dir = tempfile::tempdir().unwrap();
    let sessions = Arc::new(
        Sessions::open_writable(Arc::new(ReadContext {
            state_dir: dir.path().to_owned(),
        }))
        .unwrap(),
    );
    let expected =
        jsjson::document(include_str!("../../tests/fixtures/store/ts/expected.json")).unwrap();
    let rows = &expected["sessions"];
    for row in rows.as_array().unwrap() {
        sessions
            .shared
            .committed_record(row["id"].as_str().unwrap(), Some(row));
    }
    let mut registry = MethodRegistry::broker(None, || 0);
    register_loaded_shadow(&mut registry, sessions.clone());
    let (client, _receiver) = Connection::new();
    for method in ["session.list", "thread.list"] {
        let bytes = call(&registry, &client, method).await;
        assert_eq!(
            hex::encode(Sha256::digest(&bytes)),
            "3e77fad534b7c3bb386171c17de564472be410ab731ef777df26fabe9500c83c"
        );
    }

    let pending = sessions.list_snapshot().unwrap();
    sessions
        .shared
        .committed_record(rows[0]["id"].as_str().unwrap(), None);
    assert_eq!(&pending.into_value(), rows);
    let next = call(&registry, &client, "thread.list").await;
    assert_eq!(
        jsjson::parse_slice(&next).unwrap()["result"]
            .as_array()
            .unwrap(),
        &rows.as_array().unwrap()[1..]
    );
}
