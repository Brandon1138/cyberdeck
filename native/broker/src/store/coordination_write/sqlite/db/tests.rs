use super::*;
use crate::store::StoreError;
use rusqlite::ErrorCode;
use serde_json::json;
use sha2::Digest;
use std::{
    env, fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    process::Command,
    time::Duration,
};

const CHECKPOINT: &[u8] = include_bytes!("../../../../../tests/oracles/p2-coord/checkpoint.jsonl");

struct Fixture {
    _root: tempfile::TempDir,
    db: PathBuf,
    source: PathBuf,
    id: Uuid,
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        files::ensure_private_directory(root.path())?;
        Ok(Self {
            db: root.path().join("store.sqlite"),
            source: root.path().join("source.jsonl"),
            _root: root,
            id: Uuid::new_v4(),
        })
    }

    fn create(&self) -> Result<Database> {
        Database::create(&self.db, self.id, &self.source)
    }

    fn reopen(&self) -> Result<Database> {
        let db = Database::open(&self.db, self.id)?;
        db.validate(|_, _| Ok(()))?;
        Ok(db)
    }
}

fn row(n: usize) -> Result<Value> {
    wire::parse(
        "coordination",
        &json!({
            "transactionId":format!("10000000-0000-4000-8000-{n:012}"),
            "recordType":"worker-coordination.transaction", "schemaVersion":1,
            "persistedAt":"2026-12-15T00:00:00.000Z",
            "receipts":[{"mutationId":format!("m-{n}"),"operation":"register",
                "recordedAt":"2026-12-15T00:00:00.000Z","result":{"n":n}}]
        }),
    )
}

fn write(db: &mut Database, n: usize) -> Result<()> {
    let row = row(n)?;
    db.append(&row, wire::stringify(&row)?.as_bytes())
}

#[test]
fn interrupted_commit_reopens_as_a_whole_transaction() -> Result<()> {
    const CHILD: &str = "CD_TEST_COORD_CHILD_PATH";
    if let Some(path) = env::var_os(CHILD) {
        let id = env::var("CD_TEST_COORD_CHILD_ID").unwrap().parse().unwrap();
        let mut db = Database::open(Path::new(&path), id)?;
        db.validate(|_, _| Ok(()))?;
        if env::var_os("CD_TEST_MULTIPLE_SPILLS").is_some() {
            // Spill dirty pages and extend main before the explicit cache flush.
            db.db.pragma_update(None, "cache_size", 5)?;
            let mut large = row(2)?;
            large["receipts"][0]["result"] = "x".repeat(300_000).into();
            db.append(&large, wire::stringify(&large)?.as_bytes())?;
        } else {
            write(&mut db, 2)?;
        }
        panic!("missed interruption");
    }
    let f = Fixture::new()?;
    let mut db = f.create()?;
    write(&mut db, 1)?;
    db.close()?;
    let journal = f.db.with_file_name("store.sqlite-journal");
    for (when, exit, count) in [
        ("unflushed", 86, 1),
        ("before", 87, 1),
        ("spill", 87, 1),
        ("after", 88, 2),
    ] {
        let mut child = Command::new(env::current_exe()?);
        let stage = if when == "spill" {
            child.env("CD_TEST_MULTIPLE_SPILLS", "1");
            "before"
        } else {
            when
        };
        let status = child.args(["--exact", "store::coordination_write::sqlite::db::tests::interrupted_commit_reopens_as_a_whole_transaction"])
            .env(CHILD, &f.db)
            .env("CD_TEST_COORD_CHILD_ID", f.id.to_string())
            .env("CD_TEST_COORD_SQLITE_TRANSACTION", row(2)?["transactionId"].as_str().unwrap())
            .env("CD_TEST_COORD_SQLITE_INTERRUPT", stage)
            .status()?;
        assert_eq!(status.code(), Some(exit));
        if when != "after" {
            let raw = fs::read(&journal)?;
            assert!(raw.len() > 512);
            assert_eq!(raw[..12] == [0; 12], when == "unflushed");
            assert!(Database::reader(&f.db, f.id).is_err());
            assert_eq!(fs::read(&journal)?, raw);
            if when == "unflushed" {
                assert!(Database::open(&f.db, Uuid::new_v4()).is_err());
                assert_eq!(fs::read(&journal)?, raw);
            }
            if when != "spill" {
                reject_damaged_journals(&f, &raw, when == "unflushed")?;
            } else {
                assert!(f.db.metadata()?.len() > 200_000);
            }
        }
        let db = f.reopen()?;
        assert!(!journal.exists());
        assert_eq!(db.len(), count);
        for table in ["history", "occurrences", "heads"] {
            let actual: usize =
                db.db
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
            assert_eq!(actual, count);
        }
        db.close()?;
    }
    // Same transaction ID cannot append a second copy after a lost reply.
    assert!(write(&mut f.reopen()?, 2).is_err());
    assert_eq!(f.reopen()?.len(), 2);
    Ok(())
}

fn reject_damaged_journals(f: &Fixture, raw: &[u8], unsealed: bool) -> Result<()> {
    let main = fs::read(&f.db)?;
    let sector = u32::from_be_bytes(raw[20..24].try_into().unwrap()) as usize;
    let page = u32::from_be_bytes(raw[24..28].try_into().unwrap()) as usize;
    let mut corruptions = vec![vec![], vec![0; sector], raw[..sector + page].to_vec()];
    for i in [0, 16, 20, 24, 28, sector, sector + page + 4] {
        let mut changed = raw.to_vec();
        changed[i] ^= 1;
        corruptions.push(changed);
    }
    let mut zero = raw.to_vec();
    zero[16..20].fill(0); // A forged hot size could truncate main before playback.
    corruptions.push(zero);
    if unsealed {
        let mut changed = raw.to_vec();
        changed[sector + 4] ^= 1; // A byte not covered by SQLite's sparse checksum.
        corruptions.push(changed);
        let mut repeated = raw.to_vec();
        repeated.extend_from_slice(&raw[sector..sector + page + 8]);
        corruptions.push(repeated);
    }
    for (i, bad) in corruptions.iter().enumerate() {
        let fixture = Fixture::new()?;
        let path = fixture.db.with_file_name("store.sqlite-journal");
        files::write_atomic_private_file(&fixture.db, &main)?;
        files::write_atomic_private_file(&path, bad)?;
        assert!(Database::open(&fixture.db, f.id).is_err(), "corruption {i}");
        assert_eq!(fs::read(&path)?, *bad);
        assert_eq!(fs::read(&fixture.db)?, main);
    }
    Ok(())
}

#[test]
fn competing_reader_busy_commit_and_stale_writer_remain_fenced() -> Result<()> {
    let f = Fixture::new()?;
    let mut owner = f.create()?;
    let mut stale = f.reopen()?;
    let mut reader = Database::reader(&f.db, f.id)?;
    reader.validate(|_, _| Ok(()))?;
    assert!(write(&mut reader, 1).is_err());
    let tx = reader.db.unchecked_transaction()?;
    reader.current()?; // Pin a real read snapshot while the writer tries COMMIT.
    owner.db.busy_timeout(Duration::ZERO)?;
    let Err(StoreError::Sqlite(error)) = write(&mut owner, 1) else {
        panic!("expected SQLITE_BUSY")
    };
    assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
    tx.commit()?;
    assert!(write(&mut owner, 1).is_err());
    let mut owner = f.reopen()?;
    assert_eq!(owner.len(), 0);
    write(&mut owner, 1)?;
    assert!(reader.check().is_err());
    assert!(stale.check().is_err());
    assert!(write(&mut stale, 2).is_err());
    assert_eq!(f.reopen()?.len(), 1);
    Ok(())
}

#[test]
fn disk_full_and_failed_replay_never_allow_partial_publication() -> Result<()> {
    let f = Fixture::new()?;
    let mut db = f.create()?;
    write(&mut db, 1)?;
    let pages: i64 = db.db.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let limit: i64 = db
        .db
        .query_row(&format!("PRAGMA max_page_count={pages}"), [], |r| r.get(0))?;
    assert_eq!(limit, pages);
    let mut row = row(2)?;
    row["receipts"][0]["result"] = "x".repeat(100_000).into();
    let Err(StoreError::Sqlite(error)) = db.append(&row, wire::stringify(&row)?.as_bytes()) else {
        panic!("expected SQLITE_FULL")
    };
    assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DiskFull));
    assert!(write(&mut db, 2).is_err());
    drop(db);
    let mut db = f.reopen()?;
    assert_eq!(db.len(), 1);
    assert!(db.validate(|_, _| Err(store::corrupt())).is_err());
    assert!(write(&mut db, 2).is_err());
    let mut db = f.reopen()?;
    write(&mut db, 2)?;
    assert_eq!(f.reopen()?.len(), 2);
    Ok(())
}

#[test]
fn committed_byte_round_trip_and_historical_occurrence_order() -> Result<()> {
    let f = Fixture::new()?;
    let mut expected = CHECKPOINT.to_vec();
    assert_eq!(expected.pop(), Some(b'\n'));
    expected.extend_from_slice(b" \r\n");
    let original = [&expected[..], b"\xfftorn"].concat();
    files::write_atomic_private_file(&f.source, &original)?;
    f.create()?.close()?;
    let db = f.reopen()?;
    assert_eq!(
        db.db
            .query_row("PRAGMA page_size", [], |r| r.get::<_, usize>(0))?,
        8192
    );
    let mut exported = Vec::new();
    db.validate(|line, _| {
        exported.extend_from_slice(line.as_bytes());
        exported.push(b'\n');
        Ok(())
    })?;
    assert_eq!(db.len(), 70);
    assert_eq!(expected, exported);
    assert_eq!(fs::read(&f.source)?, original);
    for (kind, count, heads) in [("audits", 3, 0), ("receipts", 3, 1), ("events", 10, 5)] {
        let actual: i64 = db.db.query_row(
            "SELECT count(*) FROM occurrences WHERE kind=?",
            [kind],
            |r| r.get(0),
        )?;
        let indexed: i64 =
            db.db
                .query_row("SELECT count(*) FROM heads WHERE kind=?", [kind], |r| {
                    r.get(0)
                })?;
        assert_eq!((actual, indexed), (count, heads));
    }
    Ok(())
}

#[test]
fn invalid_import_is_atomic_and_preserves_evidence() -> Result<()> {
    let valid = wire::line(&row(1)?)?;
    for invalid in [
        &valid[..],
        b"{}\n",
        b"\xff\n",
        b"\n",
        b"{\"schemaVersion\":2}\n",
    ] {
        let f = Fixture::new()?;
        let bytes = [&valid[..], invalid].concat();
        files::write_atomic_private_file(&f.source, &bytes)?;
        assert!(f.create().is_err());
        assert!(Database::open(&f.db, f.id).is_err());
        assert!(f.create().is_err()); // No overwrite on retry.
        assert_eq!(fs::read(&f.source)?, bytes);
    }
    Ok(())
}

#[test]
fn revalidation_refuses_structurally_valid_but_inconsistent_state() -> Result<()> {
    let f = Fixture::new()?;
    files::write_atomic_private_file(&f.source, CHECKPOINT)?;
    f.create()?.close()?;
    assert!(Database::open(&f.db, Uuid::new_v4()).is_err());
    for sql in [
        "PRAGMA user_version=2",
        "PRAGMA application_id=0",
        "UPDATE migration SET validator=2",
        "UPDATE migration SET boundary=zeroblob(32)",
        "CREATE TRIGGER silently_skip BEFORE INSERT ON history BEGIN SELECT RAISE(IGNORE); END",
        "DROP INDEX revisions",
        "UPDATE metadata SET seq=seq+1",
        "UPDATE metadata SET max_ordinal=max_ordinal+1",
        "UPDATE history SET chain=zeroblob(32) WHERE seq=1",
        "UPDATE history SET id='other' WHERE seq=2",
        "UPDATE history SET line=cast(line||' ' AS BLOB) WHERE seq=3",
        "UPDATE occurrences SET id='other' WHERE kind='audits'",
        "DELETE FROM occurrences WHERE kind='audits'",
        "DELETE FROM heads WHERE kind='events'",
        "UPDATE heads SET seq=first_seq,pos=first_pos WHERE kind='events'",
        "UPDATE heads SET first_seq=seq,first_pos=pos WHERE kind='receipts'",
    ] {
        let copy = f.db.with_file_name("copy.sqlite");
        fs::copy(&f.db, &copy)?;
        let alter = Connection::open(&copy)?;
        alter.execute_batch(sql)?;
        drop(alter);
        let mut visited = 0;
        let result = Database::open(&copy, f.id).and_then(|db| {
            db.validate(|_, _| {
                visited += 1;
                Ok(())
            })
        });
        if sql == "UPDATE metadata SET seq=seq+1" {
            assert_eq!(visited, 0);
        }
        assert!(result.is_err(), "{sql}");
    }
    // Also reject physical truncation and trailing garbage, even if the
    // SQLite header's database-size field would hide a partial extra page.
    let initial = f.db.metadata()?.len();
    let mut file = fs::OpenOptions::new().append(true).open(&f.db)?;
    file.write_all(b"\0")?;
    drop(file);
    assert!(f.reopen().is_err());
    fs::OpenOptions::new()
        .write(true)
        .open(&f.db)?
        .set_len(initial - 1)?;
    assert!(f.reopen().is_err());
    Ok(())
}

#[test]
fn private_files_and_live_inode_are_mandatory() -> Result<()> {
    let f = Fixture::new()?;
    assert!(Database::open(&f.db, f.id).is_err());
    assert!(Database::reader(&f.db, f.id).is_err());
    assert!(!f.db.exists());
    let mut writer = f.create()?;
    let clone = f.db.with_file_name("clone.sqlite");
    let link = f.db.with_file_name("link.sqlite");
    symlink(&f.db, &link)?;
    assert!(Database::open(&link, f.id).is_err());
    fs::hard_link(&f.db, &clone)?;
    assert!(writer.check().is_err());
    assert!(f.reopen().is_err());
    fs::remove_file(&clone)?;
    drop(writer);
    fs::set_permissions(&f.db, fs::Permissions::from_mode(0o640))?;
    assert!(f.reopen().is_err());
    fs::set_permissions(&f.db, fs::Permissions::from_mode(0o600))?;
    for suffix in ["-journal", "-shm", "-wal"] {
        let sidecar = f.db.with_file_name(format!("store.sqlite{suffix}"));
        symlink(&f.db, &sidecar)?;
        assert!(Database::open(&f.db, f.id).is_err());
        assert!(Database::reader(&f.db, f.id).is_err());
        fs::remove_file(&sidecar)?;
        files::write_atomic_private_file(&sidecar, b"untrusted")?;
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o644))?;
        assert!(f.reopen().is_err());
        assert_eq!(fs::read(&sidecar)?, b"untrusted");
        fs::remove_file(sidecar)?;
    }
    fs::copy(&f.db, &clone)?;
    writer = f.reopen()?;
    fs::rename(clone, &f.db)?;
    assert!(writer.check().is_err());
    assert!(write(&mut writer, 1).is_err());
    assert_eq!(f.reopen()?.len(), 0);
    Ok(())
}

#[test]
fn differing_envelope_and_unexpected_wal_cannot_be_selected() -> Result<()> {
    let f = Fixture::new()?;
    let mut db = f.create()?;
    assert!(
        db.append(&row(1)?, wire::stringify(&row(2)?)?.as_bytes())
            .is_err()
    );
    db.close()?;
    assert_eq!(f.reopen()?.len(), 0);
    let external = Connection::open(&f.db)?;
    external.execute_batch("PRAGMA journal_mode=WAL")?;
    drop(external);
    assert!(Database::reader(&f.db, f.id).is_err());
    assert!(f.reopen().is_err());
    Ok(())
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(16))]
    #[test]
    fn imported_revisions_keep_first_position_and_last_value(
        stream in proptest::collection::vec(proptest::collection::vec(0u8..8,0..5),1..17)
    ) {
        check_revisions(stream).unwrap();
    }
}

fn check_revisions(stream: Vec<Vec<u8>>) -> Result<()> {
    // An independent insertion-order model, including duplicate keys in a
    // single array, variable transaction widths and empty arrays.
    let f = Fixture::new()?;
    let mut source = vec![];
    let mut model = indexmap::IndexMap::new();
    for (i, keys) in stream.into_iter().enumerate() {
        let seq = i + 1;
        let mut tx = row(seq)?;
        let mut receipts = vec![];
        for (pos, key) in keys.into_iter().enumerate() {
            let mut item = tx["receipts"][0].clone();
            let id = format!("key-{key}");
            item["mutationId"] = id.clone().into();
            item["result"] = json!([seq, pos]);
            let revision = model.entry(id).or_insert((seq, pos, seq, pos));
            revision.2 = seq;
            revision.3 = pos;
            receipts.push(item);
        }
        tx["receipts"] = Value::Array(receipts);
        source.extend(wire::line(&tx)?);
    }
    files::write_atomic_private_file(&f.source, &source)?;
    f.create()?.close()?;
    let db = f.reopen()?;
    let mut heads = db
        .db
        .prepare("SELECT id,first_seq,first_pos,seq,pos FROM heads ORDER BY first_seq,first_pos")?;
    let got = heads
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
            ))
        })?
        .collect::<rusqlite::Result<Vec<(String, (usize, usize, usize, usize))>>>()?;
    assert_eq!(got, model.into_iter().collect::<Vec<_>>());
    Ok(())
}

#[test]
fn prior_page_geometry_keeps_envelope_bytes_and_retries() -> Result<()> {
    let f = Fixture::new()?;
    let mut tx = row(1)?;
    let mut second = tx["receipts"][0].clone();
    second["result"] = json!({"later":true});
    tx["receipts"].as_array_mut().unwrap().push(second.clone());
    let source = format!("{} \r\n", wire::stringify(&tx)?);
    files::write_atomic_private_file(&f.source, source.as_bytes())?;
    // Create a genuine 4 KiB v1 layout. VACUUM can reorder sqlite_schema
    // and is deliberately not an accepted conversion or production path.
    private::create(&f.db)?;
    {
        let (mut db, _) = private::connect(&f.db, private::Access::Create)?;
        db.pragma_update(None, "page_size", 4096)?;
        let import = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        schema::initialize(&import)?;
        let mut tip = Tip::empty(f.id);
        tip.insert(&import, &tx, source.strip_suffix('\n').unwrap().as_bytes())?;
        tip.record_import(&import, f.id)?;
        import.commit()?;
    }
    let mut db = f.reopen()?;
    let mut receipts = Receipts::default();
    db.validate_rows(|raw, n, mut row| {
        assert_eq!(format!("{raw}\n"), source);
        receipts.index(&mut row, n, sha2::Sha256::digest(raw).into())
    })?;
    assert_eq!(receipts.len(), 1);
    assert_eq!(
        receipts.get(&db, "m-1")?.unwrap(),
        wire::stringify(&second)?
    );
    write(&mut db, 2)?;
    assert_eq!(
        db.db
            .query_row("PRAGMA page_size", [], |r| r.get::<_, usize>(0))?,
        4096
    );
    db.close()?;
    assert_eq!(f.reopen()?.len(), 2);
    Ok(())
}
