//! Unlike the original growth trial, each start gets a fresh clone of one
//! fsynced input. The last pair also verifies interrupted restart and retry.
use super::*;

#[test]
#[ignore = "isolated paired broker benchmark"]
fn compare_cloned_storage() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let class = env::var("CD_BENCH_STRATUM")?;
    let bytes = match class.as_str() {
        "small" => 4_000_000,
        "normal" | "due" => 337_000_000,
        _ => anyhow::bail!("expected small, normal or due"),
    };
    let rounds: usize = env::var("CD_BENCH_RUNS")?.parse()?;
    assert!(rounds > 0);
    let seed = tmp.path().join("seed");
    let mut file = BufWriter::new(files::open_private_append_file(&seed)?);
    let mut hash = Sha256::new();
    let (mut n, mut total) = (0, 0);
    loop {
        let mut input = row(n);
        // Retained receipt bytes keep v1's ordinary 75% policy in force.
        // Leave the last row identical to the original harness's oracle.
        let terminal = total >= bytes && class == "normal";
        if class == "normal" && !terminal {
            input["receipts"][0]["result"]["retained"] = json!("q".repeat(4352));
        }
        let line = wire::line(&input)?;
        hash.update(&line);
        file.write_all(&line)?;
        total += line.len();
        n += 1;
        if terminal || (class != "normal" && total >= bytes) {
            break;
        }
    }
    files::sync_and_close(file.into_inner()?)?;
    eprintln!("BROKER_SEED {class} {n} {total} {:x}", hash.finalize());
    let mut modes = ["jsonl", "sqlite"];
    if env::var("CD_BENCH_FIRST").as_deref() == Ok("sqlite") {
        modes.reverse();
    }
    for round in 1..=rounds {
        let pair = tempfile::tempdir_in(tmp.path())?;
        let mut digest = None;
        for mode in modes {
            let root = pair.path().join(mode);
            let path = WorkerCoordinationStore::new(&root).path;
            files::write_atomic_private_file(
                &root.join("synthetic.marker"),
                uuid::Uuid::new_v4().to_string(),
            )?;
            files::ensure_private_directory(path.parent().unwrap())?;
            assert_eq!(fs::copy(&seed, &path)?, total as u64);
            files::sync_private_file(&path)?;
            let before = path.metadata()?.ino();
            let trial = Trial {
                root: &root,
                mode,
                round,
            };
            if mode == "sqlite" {
                trial.child("activate", n)?;
            }
            trial.child(if round == rounds { "crash" } else { "work" }, n)?;
            if mode == "jsonl" {
                assert_eq!(before != path.metadata()?.ino(), class == "due");
            }
            if round == rounds {
                trial.child("recover", n + STEP)?;
                let result = fs::read(root.join("readback"))?;
                assert_eq!(result.len(), 32);
                assert_eq!(&result, digest.get_or_insert_with(|| result.clone()));
            }
        }
        modes.reverse();
    }
    Ok(())
}
