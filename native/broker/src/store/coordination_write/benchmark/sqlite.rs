//! Test-only storage experiment. Nothing here opens the application's state.
//! Keep the original ordered envelopes for export. Maintain the latest value
//! for each key in the same commit, retaining first-insertion order via rowid.
use crate::{
    jsjson::Document,
    store::{self, Result, StoreError, files, replay::Log, seen_ids::SeenIds, wire},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader, Write},
    path::Path,
};

pub(super) fn open(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
    let mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    assert_eq!(mode, "wal");
    let sync: i64 = db.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
    assert_eq!(sync, 2);
    Ok(db)
}

pub(super) fn check(db: &Connection) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    assert_eq!(version, 1);
    let status: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    assert_eq!(status, "ok");
    assert!(
        db.prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_none()
    );
    Ok(())
}

pub(super) fn checkpoint(db: &Connection) -> Result<()> {
    let result: (i64, i64, i64) = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })?;
    assert_eq!(result, (0, 0, 0));
    Ok(())
}

pub(super) fn import(db: &mut Connection, path: &Path) -> Result<usize> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE history(seq INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL, line BLOB NOT NULL) STRICT;
         CREATE TABLE heads(kind TEXT NOT NULL, id TEXT NOT NULL, secondary TEXT NOT NULL,
                            body TEXT NOT NULL, seq INTEGER NOT NULL REFERENCES history(seq),
                            UNIQUE(kind,id,secondary)) STRICT;
         PRAGMA user_version=1;",
    )?;
    let mut ids = SeenIds::default();
    let mut source = BufReader::new(File::open(path)?);
    let mut bytes = vec![];
    let mut n = 0;
    while source.read_until(b'\n', &mut bytes)? > 0 && bytes.pop() == Some(b'\n') {
        n += 1;
        // Never silently change a committed byte on a downgrade.
        let line = std::str::from_utf8(&bytes).map_err(|_| store::corrupt())?;
        let row = Document(Log::Coordination(path).record(line, n, &mut ids)?);
        insert(&tx, &row, &bytes, true)?;
        bytes.clear();
    }
    tx.commit()?;
    checkpoint(db)?;
    Ok(n)
}

// Measure how much of the indexed startup advantage survives a full semantic
// pass with v1's two projections. This does not certify projection equivalence.
pub(super) fn replay(db: &Connection, path: &Path) -> Result<usize> {
    let mut history = crate::projection::sessions::history::History::new()?;
    let mut state = super::super::State::default();
    let mut stmt = db.prepare("SELECT line FROM history ORDER BY seq")?;
    let mut rows = stmt.query([])?;
    let mut ids = SeenIds::default();
    let mut n = 0;
    while let Some(row) = rows.next()? {
        n += 1;
        let bytes = row.get_ref(0)?.as_blob().unwrap();
        let line = std::str::from_utf8(bytes).map_err(|_| store::corrupt())?;
        let row = Document(Log::Coordination(path).record(line, n, &mut ids)?);
        history.startup_row(&row)?;
        state.apply(row.into_value())?;
    }
    Ok(state.receipts.len())
}

fn insert(tx: &Transaction<'_>, row: &Value, bytes: &[u8], importing: bool) -> Result<()> {
    tx.prepare_cached("INSERT INTO history(id,line) VALUES(?,?)")?
        .execute(params![store::string(row, "transactionId")?, bytes])?;
    let seq = tx.last_insert_rowid();
    // Audits are historical occurrences in history, never keyed by auditId.
    let mut upsert = tx.prepare_cached(
        "INSERT INTO heads VALUES(?,?,?,?,?) ON CONFLICT(kind,id,secondary)
         DO UPDATE SET body=excluded.body, seq=excluded.seq",
    )?;
    for kind in [
        "subjects",
        "events",
        "checkpoints",
        "liveness",
        "handoffs",
        "receipts",
    ] {
        for item in store::list(row, kind) {
            let key = |k| store::string(item, k);
            let (id, second) = match kind {
                "subjects" => (key("subjectId")?, ""),
                "events" => (key("eventId")?, ""),
                "checkpoints" => (key("workerId")?, key("correlationId")?),
                "liveness" => (store::string(&item["controller"], "controllerId")?, ""),
                "handoffs" => (key("handoffId")?, ""),
                _ => (key("mutationId")?, ""),
            };
            // Historical files can legitimately repeat a receipt. Do not lose
            // any occurrence. Only fresh writes must claim an unused mutation.
            if kind == "receipts" && !importing && receipt(tx, id)?.is_some() {
                return Err(StoreError::Invalid("conflicting mutation"));
            }
            upsert.execute(params![kind, id, second, wire::stringify(item)?, seq])?;
        }
    }
    Ok(())
}

pub(super) fn receipt(db: &Connection, id: &str) -> Result<Option<String>> {
    Ok(db
        .prepare_cached("SELECT body FROM heads WHERE kind='receipts' AND id=?")?
        .query_row([id], |r| r.get(0))
        .optional()?)
}

pub(super) fn append(db: &mut Connection, input: Value, interrupt: bool) -> Result<bool> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row = Document(wire::parse("coordination", &input)?);
    Log::Coordination(Path::new("benchmark")).versions(&row, None)?;
    let bytes = wire::stringify(&row)?;
    let prior: Option<Vec<u8>> = tx
        .prepare_cached("SELECT line FROM history WHERE id=?")?
        .query_row([store::string(&row, "transactionId")?], |r| r.get(0))
        .optional()?;
    if prior.as_deref() == Some(bytes.as_bytes()) {
        return Ok(false);
    }
    insert(&tx, &row, bytes.as_bytes(), false)?;
    if interrupt {
        tx.cache_flush()?;
        std::process::exit(super::INTERRUPTED);
    }
    tx.commit()?;
    Ok(true)
}

fn export(db: &Connection, path: &Path) -> Result<()> {
    let mut stmt = db.prepare("SELECT line FROM history ORDER BY seq")?;
    files::write_atomic_private_body(
        path,
        |out| {
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                out.write_all(row.get_ref(0)?.as_blob().unwrap())?;
                out.write_all(b"\n")?;
            }
            Ok(())
        },
        || Ok(()),
    )
}

#[test]
fn legacy_round_trip_and_retry() -> Result<()> {
    use std::fs;
    use store::WorkerCoordinationStore;
    for source in [
        include_bytes!(
            "../../../../tests/fixtures/store/ts/orchestration/worker-coordination-v1.jsonl"
        )
        .as_slice(),
        include_bytes!("../../../../tests/oracles/p2-coord/checkpoint.jsonl").as_slice(),
    ] {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("input.jsonl");
        let target = WorkerCoordinationStore::new(dir.path());
        let mut db = open(&dir.path().join("test.db"))?;
        let cut = source.iter().rposition(|b| *b == b'\n').unwrap() + 1;
        let mut expected = source[..cut].to_vec();
        // An invalid complete row must roll back even the schema.
        fs::write(&original, [&expected[..], b"{}\n"].concat())?;
        assert!(import(&mut db, &original).is_err());
        fs::write(&original, source)?;
        import(&mut db, &original)?;
        check(&db)?;
        export(&db, &target.path)?;
        assert_eq!(fs::read(&target.path)?, expected);
        let before = target.load()?;
        for (kind, entries) in [
            ("subjects", &before.subjects),
            ("events", &before.events),
            ("checkpoints", &before.checkpoints),
            ("liveness", &before.liveness),
            ("handoffs", &before.handoffs),
            ("receipts", &before.receipts),
        ] {
            let mut expected = entries
                .iter()
                .map(wire::stringify)
                .collect::<Result<Vec<_>>>()?;
            let mut actual = db
                .prepare("SELECT body FROM heads WHERE kind=? ORDER BY rowid")?
                .query_map([kind], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // The public reader sorts events by ordinal, not insertion order.
            if kind == "events" {
                expected.sort();
                actual.sort();
            }
            assert_eq!(expected, actual, "{kind}");
        }
        let row = super::row(42);
        assert!(append(&mut db, row.clone(), false)?);
        assert!(!append(&mut db, row.clone(), false)?);
        let mut conflict = super::row(43);
        conflict["receipts"] = row["receipts"].clone();
        assert!(append(&mut db, conflict, false).is_err());
        // Export again after a new commit. The old reader must see precisely
        // the committed prefix plus that one new row, with the original intact.
        expected.extend(wire::line(&wire::parse("coordination", &row)?)?);
        export(&db, &target.path)?;
        assert_eq!(fs::read(&target.path)?, expected);
        let reopened = target.load()?;
        assert_eq!(reopened.receipts.len(), before.receipts.len() + 1);
        // Opt in after pnpm install. The normal native suite needs no Node.
        if std::env::var("CD_BENCH_TS").is_ok_and(|v| v == "1") {
            let result = std::process::Command::new("node")
                .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
                .args(["--import", "tsx", "--input-type=module", "--eval"])
                .arg(r#"
                    import { WorkerCoordinationStore } from "./src/persistence/worker-coordination-store.ts";
                    const store = new WorkerCoordinationStore(process.argv[1]);
                    process.stdout.write(JSON.stringify(await store.load()));
                "#)
                .arg(dir.path())
                .output()?;
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            let ts = crate::jsjson::parse_slice(&result.stdout)?;
            assert_eq!(ts, serde_json::to_value(reopened)?);
        }
        assert_eq!(fs::read(&original)?, source);
    }
    Ok(())
}
