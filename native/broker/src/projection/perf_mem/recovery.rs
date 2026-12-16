//! Release-only measurements on private B1 copies. Run each ignored test alone.
//! Use Startup::recover with the same current-thread runtime as the binary,
//! without binding a socket. Mach counters include non-Rust allocations.
use super::*;
use crate::{lifecycle::Startup, projection::shared::Shared, store};

fn usage() -> libc::rusage_info_v4 {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::uninit();
    // SAFETY: Darwin's rusage_info_t* is an opaque output pointer. Flavor V4
    // writes exactly one rusage_info_v4 for the caller's own PID.
    let rc = unsafe {
        libc::proc_pid_rusage(
            std::process::id() as _,
            libc::RUSAGE_INFO_V4,
            info.as_mut_ptr().cast(),
        )
    };
    assert_eq!(rc, 0);
    // SAFETY: the successful call initialized all fields in the V4 buffer.
    unsafe { info.assume_init() }
}

fn snapshot(label: &str, now: Instant) {
    let u = usage();
    eprintln!(
        "{label} ms={} live={} blocks={} peak={} rss={} footprint={} max_rss={} max_footprint={}",
        now.elapsed().as_millis(),
        LIVE.load(Relaxed),
        BLOCKS.load(Relaxed),
        PEAK.load(Relaxed),
        u.ri_resident_size,
        u.ri_phys_footprint,
        max_rss(),
        u.ri_lifetime_max_phys_footprint
    );
}

fn seconds(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "macOS, disposable migrated B1 default home and isolated process"]
async fn recovered_load() {
    let (mut paths, root) = fixture();
    paths.broker_socket_path = root.join("unused.sock");
    let prefix = paths.activity_directory().join("activity-projection.json");
    let original = std::fs::read(&prefix).unwrap();
    start();
    let now = Instant::now();
    let startup = Startup::recover(paths).unwrap();
    startup.started().unwrap();
    snapshot("ready", now);
    let registry = Arc::new(startup.methods);
    let (clients, _receivers): (Vec<_>, Vec<_>) = (0..CLIENTS).map(|_| Connection::new()).unzip();
    let mut idle = vec![usage().ri_resident_size];
    let begin = Instant::now();
    for i in 1..=seconds("PERF_MEM_IDLE", 60) {
        tokio::time::sleep_until((begin + Duration::from_secs(i)).into()).await;
        idle.push(usage().ri_resident_size);
    }
    idle.sort_unstable();
    eprintln!(
        "idle samples={} median_rss={}",
        idle.len(),
        idle[idle.len() / 2]
    );
    snapshot("idle_end", now);

    for &method in MIX {
        let calls = if method == "fleet.snapshot" {
            seconds("PERF_MEM_FLEET", 200).max(1)
        } else {
            1
        };
        let mut worst = Duration::ZERO;
        for i in 0..calls {
            let at = Instant::now();
            let bytes = call(&registry, &clients[0], method).await;
            let latency = at.elapsed();
            worst = worst.max(latency);
            if i == 0 {
                eprintln!(
                    "first/{method} us={} bytes={}",
                    latency.as_micros(),
                    bytes.len()
                );
                check_fixture(method, &bytes);
            }
        }
        eprintln!("max/{method} calls={calls} us={}", worst.as_micros());
        snapshot(method, now);
    }
    let run = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let active = run.clone();
    let sampler = std::thread::spawn(move || {
        let mut peak = [0; 2];
        while active.load(Relaxed) {
            let u = usage();
            peak[0] = peak[0].max(u.ri_resident_size);
            peak[1] = peak[1].max(u.ri_phys_footprint);
            std::thread::sleep(Duration::from_millis(10));
        }
        peak
    });
    measure(&registry, &clients, None).await;
    snapshot("load_end", now);
    run.store(false, Relaxed);
    let [rss, footprint] = sampler.join().unwrap();
    eprintln!("load_peak rss={rss} footprint={footprint}");
    for i in 1..=seconds("PERF_MEM_POST", 30) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if matches!(i, 1 | 5 | 30) {
            snapshot(&format!("post/{i}"), now);
        }
    }
    // A best-effort recorder failure must not masquerade as a memory win.
    let response = call(&registry, &clients[0], "activity.health").await;
    let health = jsjson::parse_slice(&response).unwrap();
    assert!(health["result"]["retained"].as_u64().unwrap() > 200_000);
    assert_eq!(health["result"]["degraded"], false);
    assert_eq!(std::fs::read(prefix).unwrap(), original);
    eprintln!(
        "retained={} verified_prefix=true",
        health["result"]["retained"]
    );
    registry.feed.as_ref().unwrap().shutdown("test").unwrap();
}

fn profile<T>(name: &str, build: impl FnOnce() -> T) -> T {
    let base = start();
    let blocks = BLOCKS.load(Relaxed);
    let now = Instant::now();
    let result = build();
    eprintln!(
        "cache/{name} live={} blocks={} peak_extra={} ms={}",
        LIVE.load(Relaxed) as isize - base as isize,
        BLOCKS.load(Relaxed) as isize - blocks as isize,
        PEAK.load(Relaxed) - base,
        now.elapsed().as_millis()
    );
    result
}

#[test]
#[ignore = "macOS, disposable migrated B1 default home and isolated process"]
fn caches() {
    use crate::projection::sessions::Sessions;
    let (paths, root) = fixture();
    let ctx = Arc::new(ReadContext {
        state_dir: root.clone(),
    });
    drop(profile("inbox", || {
        store::OrchestratorNotificationStore::load(&root).unwrap()
    }));
    drop(profile("activity", || {
        AgentActivityStore::open_writable(&paths.activity_directory()).unwrap()
    }));
    drop(profile("sessions", || {
        Sessions::open_writable(ctx.clone()).unwrap()
    }));
    drop(profile("mailbox", || {
        let mut inbox = store::InstructionStore::new(&root);
        drop(inbox.list_unsettled().unwrap());
        inbox
    }));
    let mut catalog = profile("catalog_writer", || {
        let mut catalog = store::SessionStore::new(&root);
        assert_eq!(catalog.load().unwrap().len(), 600);
        catalog
    });
    profile("release_catalog", || {
        assert!(!catalog.compact_if_needed().unwrap())
    });
    drop(catalog);
    drop(profile("evidence", || {
        let evidence = store::strigoi::StrigoiStore::new(&root);
        assert!(
            evidence
                .startup_evidence(crate::methods::sessions::controller_id)
                .error
                .is_none()
        );
        evidence
    }));
    let shared = Shared::new(ctx);
    let writer = store::coordination_write::Writer::default();
    let projection = profile("writer_and_reconcile", || {
        writer.startup(&shared).unwrap().unwrap()
    });
    profile("drop_reconcile", || drop(projection));
    profile("drop_writer", || drop(writer));
    profile("drop_read_projection", || drop(shared));
}
