//! Production store benchmark, separate from the historical WAL prototype.
//! See docs/coordination-qualification-benchmark.md. Child processes operate only
//! on the parent's isolated synthetic seed and never open a socket.
mod compatibility;
mod pairs;

use super::{INTERRUPTED, WORKERS, WRITES, row, usage};
use crate::{
    projection::{context::ReadContext, shared::Shared},
    store::{
        WorkerCoordinationStore,
        coordination_write::sqlite::{prepare, transition},
        files, wire,
    },
};
use anyhow::Result;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    env, fs,
    io::{BufWriter, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

const MIXED: usize = 32;
const STEP: usize = WRITES + MIXED;
const BEFORE_SQL_COMMIT: i32 = 87;

fn registry(root: &Path) -> Arc<Shared> {
    Shared::new(Arc::new(ReadContext {
        state_dir: root.to_owned(),
    }))
}

// Count logical file sizes (including archived inputs, locks and generations)
// once per inode. Never follow a selector symlink.
fn disk(root: &Path) -> std::io::Result<u64> {
    let mut dirs = vec![root.join("orchestration")];
    let mut seen = HashSet::new();
    let mut bytes = 0;
    while let Some(dir) = dirs.pop() {
        for file in fs::read_dir(dir)? {
            let file = file?;
            let meta = file.metadata()?;
            if meta.is_dir() {
                dirs.push(file.path());
            } else if meta.is_file() && seen.insert((meta.dev(), meta.ino())) {
                bytes += meta.len();
            }
        }
    }
    Ok(bytes)
}

// Parent only, between children. Ask Linux to discard clean pages of this
// fixture. Never sync dirty crash evidence or flush the host's shared caches.
#[cfg(target_os = "linux")]
fn request_eviction(root: &Path) -> Result<()> {
    use nix::fcntl::{PosixFadviseAdvice::POSIX_FADV_DONTNEED, posix_fadvise};
    use std::os::unix::fs::OpenOptionsExt;

    let uid = nix::unistd::geteuid().as_raw();
    let mut dirs = vec![root.join("orchestration")];
    let mut count = 0;
    while let Some(dir) = dirs.pop() {
        let meta = dir.symlink_metadata()?;
        anyhow::ensure!(meta.is_dir() && meta.uid() == uid);
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let before = entry.metadata()?;
            if before.is_dir() {
                dirs.push(entry.path());
            } else if before.is_file() {
                let file = fs::File::options()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(entry.path())?;
                let m = file.metadata()?;
                anyhow::ensure!(
                    m.is_file()
                        && m.uid() == uid
                        && m.nlink() == 1
                        && (m.dev(), m.ino()) == (before.dev(), before.ino())
                );
                posix_fadvise(&file, 0, 0, POSIX_FADV_DONTNEED)?;
                count += 1;
            }
        }
    }
    eprintln!("POSIX_FADV_DONTNEED requested for {count} fixture files");
    Ok(())
}

struct Trial<'a> {
    root: &'a Path,
    mode: &'a str,
    round: usize,
}

impl Trial<'_> {
    fn measure(&self, stage: &str, work: impl FnOnce() -> Result<Vec<u64>>) -> Result<()> {
        let cpu = usage().0;
        let start = Instant::now();
        let samples = work()?;
        let elapsed = start.elapsed();
        let (end, rss) = usage();
        // Preserve raw, ordered nanosecond samples. A mixed triple is one
        // durable transaction, a read of its result, then a read without a write.
        eprintln!(
            "BROKER_BENCH {}",
            json!({
                "mode": self.mode, "round": self.round, "stage": stage,
                "wall_ms": elapsed.as_secs_f64()*1000., "cpu_ms": end - cpu, "peak_mib": rss,
                "disk": disk(self.root)?, "ns": samples
            })
        );
        Ok(())
    }

    fn child(&self, stage: &str, n: usize) -> Result<()> {
        self.child_image(stage, n, None)
    }

    fn child_image(&self, stage: &str, n: usize, image: Option<&Path>) -> Result<()> {
        let executable = match (self.mode, image, env::var_os("CD_BENCH_JSONL_BIN")) {
            ("sqlite", Some(previous), _) => fs::canonicalize(previous)?,
            ("jsonl", _, Some(baseline)) => fs::canonicalize(baseline)?,
            _ => env::current_exe()?,
        };
        eprintln!("BROKER_ATTEMPT {} {} {stage}", self.round, self.mode);
        let mut cmd = Command::new(executable);
        cmd.current_dir(self.root)
            .env("CD_BENCH_CHILD_STAGE", stage)
            .env("CD_BENCH_MODE", self.mode)
            .env(
                "CD_BENCH_TOKEN",
                fs::read_to_string(self.root.join("synthetic.marker"))?,
            )
            .env("CD_BENCH_ROUND", self.round.to_string())
            .env("CD_BENCH_COUNT", n.to_string())
            .env_remove("CD_TEST_COORD_SQLITE_INTERRUPT")
            .env_remove("CD_TEST_COORD_SQLITE_TRANSACTION")
            .args([
                "--ignored",
                "--nocapture",
                "--exact",
                "store::coordination_write::benchmark::integrated::compare_broker_storage",
            ]);
        let expected = match (stage, self.mode) {
            ("crash", "sqlite") => {
                let target = row(n + STEP);
                cmd.env("CD_TEST_COORD_SQLITE_INTERRUPT", "before").env(
                    "CD_TEST_COORD_SQLITE_TRANSACTION",
                    target["transactionId"].as_str().unwrap(),
                );
                BEFORE_SQL_COMMIT
            }
            ("crash", _) => INTERRUPTED,
            _ => 0,
        };
        let mut high = disk(self.root)?;
        if env::var("CD_BENCH_EVICT").as_deref() == Ok("1") {
            #[cfg(target_os = "linux")]
            request_eviction(self.root)?;
            #[cfg(not(target_os = "linux"))]
            anyhow::bail!("CD_BENCH_EVICT requires Linux");
        }
        let mut child = cmd.spawn()?;
        if matches!(stage, "activate" | "shadow") {
            while child.try_wait()?.is_none() {
                match disk(self.root) {
                    Ok(bytes) => high = high.max(bytes),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // rename
                    Err(e) => return Err(e.into()),
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            eprintln!(
                "{stage} sampled_migration_bytes={}",
                high.max(disk(self.root)?)
            );
        }
        assert_eq!(
            child.wait()?.code(),
            Some(expected),
            "{} {stage}",
            self.mode
        );
        Ok(())
    }

    fn run(&self, stage: &str, n: usize) -> Result<()> {
        if matches!(stage, "activate" | "shadow") {
            return self.measure(stage, || {
                transition(self.root, stage)?;
                Ok(vec![])
            });
        }
        let recovering = stage == "recover";
        let owner = files::try_acquire_file_lock(&self.root.join("broker.lock.sqlite"))?.unwrap();
        let shared = registry(self.root);
        let writer = &shared.coordination;
        let check = |count: usize| -> Result<()> {
            let prior = wire::parse("coordination", &row(count - 1))?;
            writer.locked(self.root, &shared, |j| {
                let state = j.state();
                assert_eq!(state.subjects.len(), WORKERS);
                assert_eq!(j.receipt_count(), count);
                assert_eq!(state.max_ordinal as usize, count.div_ceil(8));
                assert!(j.receipt_bytes(&format!("mutation-{count}"))?.is_none());
                check_latest(j, &prior)?;
                Ok(())
            })?;
            Ok(())
        };
        self.measure(if recovering { "restart" } else { "startup" }, || {
            prepare(self.root)?;
            assert!(writer.startup(&shared)?.is_some());
            Ok(vec![])
        })?;
        check(n)?;
        if recovering {
            let input = row(n);
            self.measure("retry", || {
                writer.locked(self.root, &shared, |j| j.append(input))?;
                Ok(vec![])
            })?;
            check(n + 1)?;
            drop(shared);
            drop(owner);
            if self.mode == "shadow" {
                // Without this marker, verify would only check the v1 log.
                assert!(
                    self.root
                        .join("orchestration/coordination-sqlite.shadow")
                        .is_file()
                );
                transition(self.root, "verify")?;
            }
            return readback(self.root, n + 1);
        }
        let mut rows: Vec<_> = (n..n + STEP).map(row).collect();
        let mixed = rows.split_off(WRITES);
        let expected: Vec<_> = mixed
            .iter()
            .map(|r| wire::parse("coordination", r))
            .collect::<crate::store::Result<_>>()?;
        self.measure("serial", || {
            let mut samples = Vec::with_capacity(WRITES);
            for input in rows {
                let start = Instant::now();
                writer.locked(self.root, &shared, |j| j.append(input))?;
                samples.push(start.elapsed().as_nanos() as u64);
            }
            Ok(samples)
        })?;
        self.measure("mixed", || {
            let mut samples = Vec::with_capacity(3 * MIXED);
            for (input, canonical) in mixed.into_iter().zip(expected) {
                let start = Instant::now();
                writer.locked(self.root, &shared, |j| j.append(input))?;
                samples.push(start.elapsed().as_nanos() as u64);
                for _ in 0..2 {
                    let start = Instant::now();
                    writer.locked(self.root, &shared, |j| {
                        check_latest(j, &canonical)?;
                        Ok(())
                    })?;
                    samples.push(start.elapsed().as_nanos() as u64);
                }
            }
            Ok(samples)
        })?;
        if stage == "crash" {
            let partial = row(n + STEP);
            if self.mode == "sqlite" {
                writer.locked(self.root, &shared, |j| j.append(partial))?;
                panic!("SQLite pre-commit interruption did not fire");
            }
            let bytes = wire::line(&wire::parse("coordination", &partial)?)?;
            let path = WorkerCoordinationStore::new(self.root).path;
            files::open_private_append_file(&path)?.write_all(&bytes[..bytes.len() / 2])?;
            std::process::exit(INTERRUPTED)
        }
        Ok(())
    }
}

fn check_latest(j: &super::super::Journal<'_>, canonical: &Value) -> crate::store::Result<()> {
    let subject = &canonical["subjects"][0];
    let receipt = &canonical["receipts"][0];
    assert_eq!(
        &j.state().subjects[subject["subjectId"].as_str().unwrap()],
        subject
    );
    assert_eq!(
        j.receipt_bytes(receipt["mutationId"].as_str().unwrap())?
            .unwrap()
            .as_ref(),
        wire::stringify(receipt)?
    );
    Ok(())
}

// Outside the timed path, replay through the public store and compare every
// collection, including array order and all receipt/audit occurrences.
fn readback(root: &Path, n: usize) -> Result<()> {
    let state = WorkerCoordinationStore::new(root).load()?;
    assert_eq!(state.subjects.len(), WORKERS);
    assert_eq!(state.audits.len(), n);
    assert_eq!(state.events.len(), n.div_ceil(8));
    assert_eq!(state.receipts.len(), n);
    for (i, (audit, receipt)) in state.audits.iter().zip(&state.receipts).enumerate() {
        let id = format!("mutation-{i}");
        assert_eq!(receipt["mutationId"], id);
        assert_eq!(audit["mutationId"], id);
    }
    let mut hash = Sha256::new();
    for entries in [
        state.subjects,
        state.audits,
        state.events,
        state.receipts,
        state.checkpoints,
        state.handoffs,
        state.liveness,
    ] {
        hash.update((entries.len() as u64).to_be_bytes());
        for item in entries {
            hash.update(wire::line(&item)?);
        }
    }
    files::write_atomic_private_file(&root.join("readback"), hash.finalize())?;
    Ok(())
}

#[test]
#[ignore = "manual broker storage benchmark, synthetic state only"]
fn compare_broker_storage() -> Result<()> {
    if let Ok(stage) = env::var("CD_BENCH_CHILD_STAGE") {
        let root = env::current_dir()?;
        assert_eq!(
            fs::read_to_string(root.join("synthetic.marker"))?,
            env::var("CD_BENCH_TOKEN")?
        );
        return Trial {
            root: &root,
            mode: &env::var("CD_BENCH_MODE")?,
            round: env::var("CD_BENCH_ROUND")?.parse()?,
        }
        .run(&stage, env::var("CD_BENCH_COUNT")?.parse()?);
    }
    let tmp = tempfile::tempdir()?;
    let target: usize = env::var("CD_BENCH_BYTES")
        .unwrap_or("4000000".into())
        .parse()?;
    let rounds: usize = env::var("CD_BENCH_RUNS").unwrap_or("3".into()).parse()?;
    assert!(rounds > 0);
    let seed = tmp.path().join("seed");
    let mut file = BufWriter::new(files::open_private_append_file(&seed)?);
    let (mut n, mut bytes) = (0, 0);
    while n < WORKERS || bytes < target {
        let line = wire::line(&row(n))?;
        file.write_all(&line)?;
        bytes += line.len();
        n += 1;
    }
    files::sync_and_close(file.into_inner()?)?;
    eprintln!("seed_rows={n} bytes={bytes} sqlite={}", rusqlite::version());
    let mut modes = vec!["jsonl", "sqlite"];
    if env::var("CD_BENCH_SHADOW").is_ok_and(|v| v == "1") {
        modes.push("shadow");
    }
    for &mode in &modes {
        let root = tmp.path().join(mode);
        let path = WorkerCoordinationStore::new(&root).path;
        files::write_atomic_private_file(
            &root.join("synthetic.marker"),
            uuid::Uuid::new_v4().to_string(),
        )?;
        files::ensure_private_directory(path.parent().unwrap())?;
        fs::copy(&seed, &path)?;
        files::sync_private_file(&path)?;
        if mode != "jsonl" {
            Trial {
                root: &root,
                mode,
                round: 0,
            }
            .child(
                if mode == "sqlite" {
                    "activate"
                } else {
                    "shadow"
                },
                n,
            )?;
        }
    }
    for round in 1..=rounds {
        let stage = if round == rounds { "crash" } else { "work" };
        for &mode in &modes {
            Trial {
                root: &tmp.path().join(mode),
                mode,
                round,
            }
            .child(stage, n)?;
        }
        n += STEP;
        modes.rotate_left(1);
    }
    let mut digest = None;
    for mode in modes {
        let root = tmp.path().join(mode);
        Trial {
            root: &root,
            mode,
            round: rounds + 1,
        }
        .child("recover", n)?;
        let result = fs::read(root.join("readback"))?;
        assert_eq!(result.len(), 32);
        assert_eq!(&result, digest.get_or_insert_with(|| result.clone()));
    }
    Ok(())
}
