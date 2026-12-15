use cyberdeck_broker::store::{files::*, lines::committed_file_lines, *};
use serde_json::{Value, json};
use std::fs::{self, File, Permissions};
use std::io::{Seek, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Default, Clone)]
struct Rows {
    values: Vec<Value>,
    tail: Vec<u8>,
}
#[derive(Default)]
struct Fold(Arc<AtomicUsize>);
impl JournalFold for Fold {
    type State = Rows;
    fn fold(&self, state: &mut Rows, line: &str, n: usize) -> Result<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        assert_eq!(n, state.values.len() + 1);
        state.values.push(serde_json::from_str(line)?);
        Ok(())
    }
    fn tail(&self, state: &mut Rows, bytes: &[u8]) -> Result<()> {
        state.tail = bytes.into();
        Ok(())
    }
}

#[test]
fn own_batches_external_growth_overwrite_replacement_and_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("log");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut log = ValidatedJournal::new(&path, Fold(calls.clone()));
    let (_, empty) = log.read_snapshot(|_| ())?;
    log.append(&json!("α"), Some(&empty))?;
    let mut first = log.read()?;
    first.values[0] = Value::Null;
    log.append(&json!(1), None)?;
    log.append(&json!(2), None)?;
    assert_eq!(log.read()?.values, [json!("α"), json!(1), json!(2)]);
    assert_eq!(log.read_selected(|s| s.values.len())?, 3);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    let (_, old) = log.read_snapshot(|_| ())?;
    open_private_append_file(&path)?.write_all(b"3\n")?;
    assert_eq!(log.read()?.values.len(), 4);
    assert_eq!(calls.load(Ordering::Relaxed), 7);
    assert!(matches!(
        log.append(&json!(4), Some(&old)),
        Err(StoreError::Changed(_))
    ));
    assert_eq!(log.read()?.values.len(), 4);
    fs::write(&path, "\"β\"\n1\n2\n3\n")?;
    assert_eq!(log.read()?.values[0], "β");
    write_atomic_private_file(&path, "\"α\"\n1\n2\n3\n")?;
    assert_eq!(log.read()?.values[0], "α");
    open_private_append_file(&path)?.write_all(b"4\n{bad}\n")?;
    assert!(log.read().is_err());
    assert!(log.read().is_err());
    fs::write(&path, b"5\n")?;
    assert_eq!(log.read()?.values, [json!(5)]);
    fs::remove_file(&path)?;
    assert!(log.read()?.values.is_empty());
    Ok(())
}

#[test]
fn torn_suffix_requires_its_original_token_and_rechecks_before_rename() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("log");
    let mut log = ValidatedJournal::new(&path, Fold::default());
    fs::write(&path, b"1\n\"\xf0\x9f")?;
    let (state, snapshot) = log.read_snapshot(Clone::clone)?;
    assert_eq!(state.tail, b"\"\xf0\x9f");
    assert_eq!(snapshot.committed_bytes(), 2);
    assert!(snapshot.has_tail());
    let mut foreign = ValidatedJournal::new(&path, Fold::default());
    foreign.read()?;
    assert!(foreign.repair_tail(&snapshot).is_err());
    assert!(log.append(&json!(1), Some(&snapshot)).is_err());
    assert!(log.repair_tail(&snapshot).is_err());
    let (_, token) = log.read_snapshot(|_| ())?;
    open_private_append_file(&path)?.write_all(b"\xa6\x80\"\n")?;
    assert!(log.repair_tail(&token).is_err());
    assert_eq!(log.read()?.values, [json!(1), json!("🦀")]);
    open_private_append_file(&path)?.write_all(b"2")?;
    let (_, token) = log.read_snapshot(|_| ())?;
    let ino = path.metadata()?.ino();
    log.repair_tail(&token.clone())?;
    assert_ne!(ino, path.metadata()?.ino());
    assert_eq!(fs::read_to_string(&path)?, "1\n\"🦀\"\n");
    assert!(log.assert_current(&token).is_err());
    assert!(log.repair_tail(&token).is_err());
    Ok(())
}

#[test]
fn partial_utf8_and_crlf_across_chunks_keep_exact_offsets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("offsets");
    let mut buf = vec![b'a'; 65535];
    buf.extend_from_slice("🦀\r\n\n".as_bytes());
    let boundary = buf.len() as u64;
    buf.extend_from_slice(b"\xf0\x9f");
    fs::write(&path, &buf)?;
    let mut file = File::open(&path)?;
    let mut scanned = Vec::new();
    let mut seen = Vec::new();
    let mut tail = Vec::new();
    let result = committed_file_lines(
        &file,
        0,
        None,
        |chunk| scanned.extend_from_slice(chunk),
        |line, offset, len| {
            seen.push((line.to_owned(), offset, len));
            Ok(())
        },
        |bytes| {
            tail.extend_from_slice(bytes);
            Ok(())
        },
    )?;
    assert_eq!(file.stream_position()?, 0);
    assert_eq!(scanned, buf);
    assert!(seen[0].0.ends_with("🦀\r"));
    assert_eq!(seen[1], (String::new(), boundary - 1, 1));
    assert_eq!(tail, b"\xf0\x9f");
    assert_eq!(result.committed_bytes, boundary);
    let mut cursor = JsonlOffsetReader::default();
    let mut records = Vec::<(String, u64, usize)>::new();
    let scan = |cursor: &mut JsonlOffsetReader, records: &mut Vec<(String, u64, usize)>| {
        cursor.scan(&path, records, Vec::clear, |rows, line, offset, len| {
            rows.push((line.into(), offset, len));
            Ok(())
        })
    };
    scan(&mut cursor, &mut records)?;
    assert!(records[0].0.ends_with('🦀'));
    assert_eq!(cursor.offset(), boundary);
    open_private_append_file(&path)?.write_all(b"\xa6\x80\n")?;
    scan(&mut cursor, &mut records)?;
    scan(&mut cursor, &mut records)?;
    assert_eq!(records.len(), 3);
    assert_eq!(records[2], ("🦀".into(), boundary, 5));
    for content in ["x\n", "z\n", "j\nmore\n"] {
        fs::write(&path, content)?;
        scan(&mut cursor, &mut records)?;
        assert_eq!(records.len(), content.lines().count());
        assert_eq!(records[0].0, content[..1]);
    }
    write_atomic_private_file(&path, "replacement\n")?;
    scan(&mut cursor, &mut records)?;
    assert_eq!(records.len(), 1);
    fs::remove_file(path.clone())?;
    scan(&mut cursor, &mut records)?;
    assert!(records.is_empty());
    assert_eq!(cursor.offset(), 0);
    Ok(())
}

fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o7777
}
#[test]
fn modes_atomic_publish_guard_and_cleanup() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let parent = dir.path().join("nested/private");
    let path = parent.join("test");
    write_atomic_private_file(&path, "before")?;
    assert_eq!(mode(&parent), 0o700);
    assert_eq!(mode(&path), 0o600);
    let result = write_atomic_private_body(
        &path,
        |f| {
            f.write_all(b"after")?;
            Ok(())
        },
        || {
            assert_eq!(fs::read(&path)?, b"before");
            Err(StoreError::Changed("changed"))
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read(&path)?, b"before");
    assert_eq!(fs::read_dir(&parent)?.count(), 1);
    fs::set_permissions(&parent, Permissions::from_mode(0o755))?;
    fs::set_permissions(&path, Permissions::from_mode(0o644))?;
    open_private_append_file(&path)?.write_all(b"!")?;
    assert_eq!(mode(&parent), 0o700);
    assert_eq!(mode(&path), 0o600);
    sync_private_file(&path)?;
    let stamp = lines::Version::from(path.metadata()?);
    drop(open_private_append_file(&path)?);
    assert_eq!(lines::Version::from(path.metadata()?), stamp);
    Ok(())
}

#[test]
fn sqlite_immediate_transaction_excludes_other_handles_and_releases_on_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let journal = dir.path().join("events");
    let path = dir.path().join("events.lock.sqlite");
    let result: Result<()> = with_journal_exclusivity(&journal, || {
        assert_eq!(mode(&path), 0o600);
        assert!(try_acquire_file_lock(&path)?.is_none());
        Err(StoreError::Invalid("failed operation"))
    });
    assert!(result.is_err());
    assert!(try_acquire_file_lock(&path)?.is_some());
    Ok(())
}

#[test]
fn js_number_and_index_key_wire_order() -> Result<()> {
    let row = json!({"z":[0.0,-0.0,1e-7,1e-6,1e20,1e21,1e100],"10":true,"2":false,"01":null});
    assert_eq!(
        stringify(&row)?,
        r#"{"2":false,"10":true,"z":[0,0,1e-7,0.000001,100000000000000000000,1e+21,1e+100],"01":null}"#
    );
    Ok(())
}

#[test]
fn full_replay_keeps_raw_tail_and_never_uses_fold_repair() -> Result<()> {
    fn length(file: Option<&File>) -> Result<u64> {
        match file {
            None => Ok(0),
            Some(mut reader) => Ok(std::io::copy(&mut reader, &mut std::io::sink())?),
        }
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("log");
    let mut store = ValidatedJournal::new(&path, FullReplay(length));
    assert_eq!(store.read()?, 0);
    fs::write(&path, "1\n2")?;
    let (n, snapshot) = store.read_snapshot(|v| *v)?;
    assert_eq!(n, 3);
    assert!(!snapshot.has_tail());
    assert_eq!(snapshot.committed_bytes(), 3);
    assert!(store.repair_tail(&snapshot).is_err());
    // Permission repair changes ctime. CAS must not use a pre-repair token.
    fs::set_permissions(&path, Permissions::from_mode(0o644))?;
    let (_, stale) = store.read_snapshot(|_| ())?;
    assert!(matches!(
        store.append(&json!(3), Some(&stale)),
        Err(StoreError::Changed(_))
    ));
    let (_, snapshot) = store.read_snapshot(|_| ())?;
    store.append(&json!(3), Some(&snapshot))?;
    assert_eq!(store.read()?, 5);
    let mut folded = ValidatedJournal::new(path, Fold::default());
    assert_eq!(folded.read()?.values, [json!(1), json!(23)]);
    Ok(())
}

#[test]
fn repeated_races_do_not_publish_any_intermediate_projection() -> Result<()> {
    struct ReplaceDuringReplay(std::path::PathBuf);
    impl JournalFold for ReplaceDuringReplay {
        type State = String;
        fn fold(&self, value: &mut String, line: &str, _: usize) -> Result<()> {
            value.push_str(line);
            write_atomic_private_file(&self.0, "2\n")
        }
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("race");
    fs::write(&path, "1\n")?;
    let mut log = ValidatedJournal::new(&path, ReplaceDuringReplay(path.clone()));
    assert!(matches!(
        log.read(),
        Err(StoreError::Changed("Journal changed during validation"))
    ));
    Ok(())
}

#[test]
fn shortest_decimal_ties_and_exponents_match_node() -> Result<()> {
    let v = json!([
        1000000000000000128_u64,
        1_424_953_923_781_206.0 + 0.25,
        1.1754943508222875e-38,
        1e-6,
        1e21,
        1e-7,
        1e20,
        -0.0,
        2.2250738585072014e-308
    ]);
    assert_eq!(
        stringify(&v)?,
        "[1000000000000000100,1424953923781206.2,1.1754943508222875e-38,0.000001,1e+21,1e-7,100000000000000000000,0,2.2250738585072014e-308]"
    );
    Ok(())
}

#[test]
fn replacement_after_copy_and_close_is_preserved_by_the_actual_repair_guard() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("log");
    fs::write(&path, "1\n{")?;
    let mut journal = ValidatedJournal::new(&path, Fold::default());
    let (_, token) = journal.read_snapshot(|_| ())?;
    let mut called = false;
    let err = journal
        .repair_tail_with_hook(&token, || {
            called = true;
            let pending = fs::read_dir(dir.path())?
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|s| s == "pending"))
                .unwrap();
            assert_eq!(fs::read(&pending)?, b"1\n");
            // The copy has already passed both descriptor checks. Change the
            // directory entry without changing the length of the authority.
            write_atomic_private_file(&path, b"2\n3")?;
            Ok(())
        })
        .unwrap_err();
    assert!(called);
    assert!(matches!(
        err,
        StoreError::Changed("Journal changed before publication")
    ));
    assert_eq!(fs::read(&path)?, b"2\n3");
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    assert_eq!(journal.read()?.values, [json!(2)]);
    Ok(())
}
