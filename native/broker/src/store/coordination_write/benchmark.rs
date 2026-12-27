//! Manual storage comparison. See docs/coordination-benchmark.md. No sockets,
//! providers, or application paths. The parent owns the entire temporary tree.
mod integrated;
mod sqlite;

use crate::{
    projection::{context::ReadContext, shared::Shared},
    store::{WorkerCoordinationStore, files, jobs::iso, wire},
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{BufWriter, Write},
    path::Path,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

const WRITES: usize = 64;
const INTERRUPTED: i32 = 73;
const WORKERS: usize = 127;

// Similar shape to scripts/bench-state-fixtures.ts, with one receipt per
// mutation so both implementations carry the cost of idempotency history.
fn row(n: usize) -> Value {
    let worker = n % WORKERS;
    let id = |group, i| format!("10000000-0000-4000-8{group:03}-{i:012}");
    let subject = id(1, worker);
    let time = 1797292800000 + n as i64 * 10;
    let at = iso(time);
    let until = iso(time + 60_000);
    let actor = json!({"controllerId":"orchestrator:fleet","familyId":"orchestrator:fleet",
        "scope":{"kind":"fleet","scopeId":"fleet"}});
    let op = if n < WORKERS { "register" } else { "renew" };
    let mutation = format!("mutation-{n}");
    let mut row = json!({
        "schemaVersion":1, "recordType":"worker-coordination.transaction",
        "transactionId":id(2,n), "persistedAt":at,
        "subjects":[{"schemaVersion":1,"subjectId":subject,"subjectKind":"worker",
            "lifecycle":"working","updatedAt":at,
            "origin":{"creatorControllerId":actor["controllerId"],"creatorSessionId":id(3,0),
                "taskId":subject,"threadId":subject,"createdAt":iso(1797292800000)},
            "resources":{"sessionId":subject,"eventStreamId":format!("worker:{subject}")},
            "lease":{"leaseId":id(4,worker),"version":1,"state":"active","controller":actor,
                "issuedAt":iso(1797292800000),"renewedAt":at,"expiresAt":until,"tokenHash":"a".repeat(64)},
            "decisionGate":{"state":"none"}}],
        "audits":[{"auditId":id(5,n),"mutationId":mutation,"operation":op,"actor":actor,
            "occurredAt":at,"subjectId":subject,"newController":actor,"newLeaseState":"active",
            "reason":"fixture","outcome":"ok"}],
        "receipts":[{"mutationId":mutation,"operation":op,"recordedAt":at,
            "result":{"mutationId":mutation,"operation":op,"idempotentReplay":false,
                "outcomes":[{"subjectId":subject,"code":"ACQUIRED","leaseVersion":1,
                    "currentController":actor,"leaseExpiresAt":until}]}}],
        "events":[], "checkpoints":[], "liveness":[], "handoffs":[]
    });
    if n.is_multiple_of(8) {
        row["events"] = json!([{"schemaVersion":1,"eventId":id(6,n),"ordinal":n/8+1,
            "sequence":n/(8*WORKERS)+1,"workerId":subject,"taskId":subject,"controllerLeaseVersion":1,
            "kind":"PROGRESS","severity":"info","interventionRequired":false,
            "summary":"Synthetic progress ".repeat(30),"continuation":"continuing",
            "evidenceRefs":[],"changedAssumptions":[],"timestamp":at,"receivedAt":at,
            "submissionHash":"b".repeat(64),"state":"closed"}]);
    }
    row
}

fn usage() -> (f64, f64) {
    let mut slot = std::mem::MaybeUninit::uninit();
    // SAFETY: getrusage writes a complete rusage on success.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, slot.as_mut_ptr()) },
        0
    );
    // SAFETY: success checked above.
    let u = unsafe { slot.assume_init() };
    let ms = |v: libc::timeval| v.tv_sec as f64 * 1000. + v.tv_usec as f64 / 1000.;
    let kib = if cfg!(target_os = "macos") { 1024. } else { 1. };
    (
        ms(u.ru_utime) + ms(u.ru_stime),
        u.ru_maxrss as f64 / kib / 1024.,
    )
}

fn report(stage: &str, path: &Path, start: Instant, cpu: f64) -> Result<()> {
    let wall = start.elapsed().as_secs_f64() * 1000.;
    let (end, rss) = usage();
    let mut size = 0;
    for file in fs::read_dir(path.parent().unwrap())? {
        size += file?.metadata()?.len();
    }
    eprintln!(
        "{stage} wall_ms={wall:.3} cpu_ms={:.3} peak_MiB={rss:.2} active={} total={size}",
        end - cpu,
        path.metadata()?.len()
    );
    Ok(())
}

fn run(stage: &str, n: usize) -> Result<()> {
    let root = env::current_dir()?;
    let log = WorkerCoordinationStore::new(&root).path;
    let path = root.join("wal/history.db");
    if stage == "import" {
        let cpu = usage().0;
        let start = Instant::now();
        let mut db = sqlite::open(&path)?;
        assert_eq!(sqlite::import(&mut db, &log)?, n);
        return report(stage, &path, start, cpu);
    }
    let sql = stage.starts_with("sqlite");
    let recovery = stage.ends_with("recover");
    let path = if sql { path } else { log };
    let n = if recovery { n + WRITES } else { n };
    let count = if recovery { 1 } else { WRITES };
    let rows: Vec<_> = (n..n + count).map(row).collect();
    let prior = row(n - 1);
    let prior = &wire::parse("coordination", &prior)?["receipts"][0];
    let last = format!("mutation-{}", n - 1);
    let next = format!("mutation-{n}");
    let cpu = usage().0;
    let start = Instant::now();
    let shared = Shared::new(Arc::new(ReadContext {
        state_dir: root.clone(),
    }));
    let writer = &shared.coordination;
    let mut db = if sql {
        let db = sqlite::open(&path)?;
        sqlite::check(&db)?;
        if stage == "sqlite-replay" {
            assert_eq!(sqlite::replay(&db, &path)?, n);
            return report(stage, &path, start, cpu);
        }
        let total: usize = db.query_row(
            "SELECT count(*) FROM heads WHERE kind='receipts'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(total, n);
        assert_eq!(
            sqlite::receipt(&db, &last)?.unwrap(),
            wire::stringify(prior)?
        );
        assert!(sqlite::receipt(&db, &next)?.is_none());
        Some(db)
    } else {
        assert!(writer.startup(&shared)?.is_some());
        writer.locked(&root, &shared, |j| {
            assert_eq!(j.state().receipts.len(), n);
            assert_eq!(j.state().receipts[&last].as_ref(), wire::stringify(prior)?);
            assert!(!j.state().receipts.contains_key(&next));
            Ok(())
        })?;
        None
    };
    report(stage, &path, start, cpu)?;
    let mut latencies = vec![];
    let cpu = usage().0;
    let start = Instant::now();
    for input in rows {
        let then = Instant::now();
        if let Some(db) = &mut db {
            assert!(sqlite::append(db, input, false)?);
        } else {
            writer.locked(&root, &shared, |j| j.append(input))?;
        }
        latencies.push(then.elapsed());
    }
    report("append", &path, start, cpu)?;
    latencies.sort();
    let pct = |p: usize| latencies[(count * p).div_ceil(100) - 1].as_secs_f64() * 1000.;
    let secs = latencies.iter().sum::<Duration>().as_secs_f64();
    eprintln!(
        "writes={count} tx_s={:.2} p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
        count as f64 / secs,
        pct(50),
        pct(95),
        pct(100)
    );
    if recovery {
        if let Some(db) = db {
            assert!(sqlite::receipt(&db, &next)?.is_some());
            let cpu = usage().0;
            let start = Instant::now();
            sqlite::checkpoint(&db)?;
            report("checkpoint", &path, start, cpu)?;
        } else {
            writer.locked(&root, &shared, |j| {
                assert!(j.state().receipts.contains_key(&next));
                Ok(())
            })?;
        }
        return Ok(());
    }
    // Leave an interrupted next write after the measured successes, without
    // running Rust destructors. This is process death, not a power-loss test.
    let partial = row(n + count);
    if let Some(mut db) = db {
        sqlite::append(&mut db, partial, true)?;
        unreachable!();
    }
    let bytes = wire::line(&wire::parse("coordination", &partial)?)?;
    let mut file = files::open_private_append_file(&path)?;
    file.write_all(&bytes[..bytes.len() / 2])?;
    std::process::exit(INTERRUPTED)
}

#[test]
#[ignore = "manual release benchmark, synthetic state only"]
fn compare_coordination_storage() -> Result<()> {
    if let Ok(stage) = env::var("CD_TEST_STORAGE_CHILD") {
        return run(&stage, fs::read_to_string("synthetic.rowcount")?.parse()?);
    }
    let tmp = tempfile::tempdir()?;
    let path = WorkerCoordinationStore::new(tmp.path()).path;
    let mut file = BufWriter::new(files::open_private_append_file(&path)?);
    let target: usize = env::var("CD_BENCH_BYTES")
        .unwrap_or("4000000".into())
        .parse()?;
    let mut n = 0;
    let mut size = 0;
    while n < WORKERS || size < target {
        let bytes = wire::line(&row(n))?;
        file.write_all(&bytes)?;
        size += bytes.len();
        n += 1;
    }
    files::sync_and_close(file.into_inner()?)?;
    fs::write(tmp.path().join("synthetic.rowcount"), n.to_string())?;
    files::ensure_private_directory(&tmp.path().join("wal"))?;
    eprintln!("rows={n} bytes={size} sqlite={}", rusqlite::version());
    for stage in [
        "import",
        "sqlite-replay",
        "jsonl",
        "jsonl-recover",
        "sqlite",
        "sqlite-recover",
    ] {
        let status = Command::new(env::current_exe()?)
            .current_dir(tmp.path())
            .env("CD_TEST_STORAGE_CHILD", stage)
            .args([
                "--ignored",
                "--nocapture",
                "--exact",
                "store::coordination_write::benchmark::compare_coordination_storage",
            ])
            .status()?;
        let expected = if matches!(stage, "jsonl" | "sqlite") {
            INTERRUPTED
        } else {
            0
        };
        assert_eq!(status.code(), Some(expected), "{stage}");
    }
    Ok(())
}
