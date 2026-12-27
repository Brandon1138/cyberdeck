use super::*;
use crate::jsjson::Js;
use crate::projection::sessions::activity::project;
use std::io::Write;

fn projected(history: &History) -> Vec<Value> {
    let mut events = vec![];
    project(history, |mut event| {
        event["observedAt"] = Value::Null;
        events.push(event);
        Ok(true)
    })
    .unwrap();
    events
}

#[test]
fn spill_preserves_audits_event_order_updates_and_error_location() {
    let root = tempfile::tempdir().unwrap();
    let store = WorkerCoordinationStore::new(root.path());
    fs::create_dir(root.path().join("orchestration")).unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/store/ts/orchestration/worker-coordination-v1.jsonl");
    let mut body = fs::read(path).unwrap();
    // Repeated reports update in place. Preserve the torn suffix.
    let end = body.iter().rposition(|b| *b == b'\n').unwrap() + 1;
    let tail = body.split_off(end);
    let committed = std::str::from_utf8(&body).unwrap().to_owned();
    let mut deep = false;
    for line in committed.lines().cycle().take(12) {
        let mut row = jsjson::document(line).unwrap();
        row["transactionId"] = Uuid::new_v4().to_string().into();
        if !deep && row["receipts"][0].is_object() {
            let body = format!("{}null{}", "[".repeat(8192), "]".repeat(8192));
            row["receipts"][0]["result"] = jsjson::parse(&body).unwrap();
            // Non-scalar UTF-16 must survive both identity extraction
            // and the SQLite event body round trip.
            row["events"][0]["eventId"] = jsjson::from_utf16([0xd800]).into();
            deep = true;
        }
        if let Some(audit) = row
            .get_mut("audits")
            .and_then(Value::as_array_mut)
            .and_then(|a| a.first_mut())
        {
            audit["auditId"] = Uuid::new_v4().to_string().into();
        }
        body.extend(jsjson::to_vec(&Js(&row)).unwrap());
        body.push(b'\n');
    }
    assert!(deep);
    body.extend(tail);
    fs::write(&store.path, &body).unwrap();
    let regular = History::open(root.path()).unwrap();
    let mut full = store.replay_copy().unwrap();
    full.discard_receipts();
    let mut large = body.clone();
    large.resize(4 * 1024 * 1024 + 1, b'x');
    fs::write(&store.path, &large).unwrap();
    let chunked = History::open(root.path()).unwrap();
    assert!(regular.state.audits.is_empty());
    assert!(regular.state.events.is_empty());
    assert!(regular.state.receipts.is_empty());
    assert!(
        full.events
            .iter()
            .any(|e| e["eventId"] == jsjson::from_utf16([0xd800]))
    );
    assert_eq!(regular.state.subjects, chunked.state.subjects);
    assert_eq!(regular.state.liveness, chunked.state.liveness);
    assert_eq!(regular.state.handoffs, chunked.state.handoffs);
    assert_eq!(regular.state.checkpoints, chunked.state.checkpoints);
    let mut events = Vec::new();
    chunked
        .events(|e| {
            events.push(e.clone());
            Ok(())
        })
        .unwrap();
    let ids = |rows: &[Value]| {
        rows.iter()
            .map(|r| r["eventId"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&full.events), ids(&events));
    let mut query = chunked
        .db
        .prepare("SELECT page FROM events ORDER BY ordinal,rowid")
        .unwrap();
    let pages = query
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|r| jsjson::parse(&r.unwrap()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(pages, full.events.iter().map(compact).collect::<Vec<_>>());
    let mut audits = vec![];
    regular
        .audits(|a| {
            audits.push(a["auditId"].clone());
            Ok(())
        })
        .unwrap();
    assert_eq!(
        audits,
        full.audits
            .iter()
            .map(|a| a["auditId"].clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(projected(&regular), projected(&chunked));
    let committed =
        std::str::from_utf8(&body[..=body.iter().rposition(|b| *b == b'\n').unwrap()]).unwrap();
    fs::write(
        &store.path,
        format!(
            "{committed}{}\ninvalid\n{}",
            committed.lines().next().unwrap(),
            "x".repeat(4 * 1024 * 1024)
        ),
    )
    .unwrap();
    let expected = store.replay_copy().unwrap_err();
    let err = History::open(root.path()).err().unwrap();
    assert_eq!(err.to_string(), expected.to_string());
    assert_eq!(err.code(), expected.code());
    assert_eq!(err.line(), expected.line());
    assert_eq!(err.code(), "DUPLICATE_TRANSACTION_ID");
}

fn transaction() -> String {
    format!(
        r#"{{"schemaVersion":1,"recordType":"worker-coordination.transaction","transactionId":"{}","persistedAt":"2026-01-01T00:00:00Z"}}"#,
        Uuid::new_v4()
    )
}

fn append(path: &Path, line: &str) {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
    file.sync_all().unwrap();
}

#[test]
fn sql_startup_commit_and_refresh_match_jsonl_revisions() -> Result<()> {
    use crate::{
        projection::{context::ReadContext, shared::Shared},
        store::{coordination_write::sqlite, files},
    };
    use std::sync::Arc;

    fn compare(history: &History, reference: &History) -> Result<()> {
        assert_eq!(history.state.subjects, reference.state.subjects);
        assert_eq!(history.state.liveness, reference.state.liveness);
        assert_eq!(history.state.handoffs, reference.state.handoffs);
        assert_eq!(projected(history), projected(reference));
        for sql in [
            "SELECT body FROM audits ORDER BY rowid",
            "SELECT feed FROM events ORDER BY ordinal,rowid",
            "SELECT page FROM events ORDER BY ordinal,rowid",
            "SELECT correlation FROM pending ORDER BY worker,correlation",
        ] {
            let rows = |h: &History| -> rusqlite::Result<Vec<String>> {
                h.db.prepare(sql)?.query_map([], |r| r.get(0))?.collect()
            };
            assert_eq!(rows(history)?, rows(reference)?, "{sql}");
        }
        Ok(())
    }

    let fixture = include_bytes!(
        "../../../../tests/fixtures/store/ts/orchestration/worker-coordination-v1.jsonl"
    );
    let mut lines = fixture.split(|&b| b == b'\n').skip(1);
    let mut first = jsjson::parse_slice(lines.next().unwrap())?;
    let mut revision = jsjson::parse_slice(lines.next().unwrap())?;
    jsjson::discard(first["receipts"].take());
    first["receipts"] = Value::Array(vec![]);
    // Insert a smaller key second, then revise the first key. Neither
    // sorting by key nor moving a revision to the end is correct.
    for field in ["subjects", "liveness", "handoffs"] {
        let entries = first[field].as_array_mut().unwrap();
        entries.push(entries[0].clone());
    }
    first["subjects"][1]["subjectId"] = "00000000-0000-4000-8000-000000000000".into();
    first["liveness"][1]["controller"]["controllerId"] = "orchestrator:a".into();
    first["handoffs"][1]["handoffId"] = "00000000-0000-4000-8000-000000000002".into();
    revision["liveness"] = Value::Array(vec![first["liveness"][0].clone()]);
    revision["liveness"][0]["reason"] = "revised".into();
    revision["events"][0]["ordinal"] = 1.into(); // tie with event-4
    let v1 = tempfile::tempdir()?;
    let sql = tempfile::tempdir()?;
    let source = WorkerCoordinationStore::new(v1.path()).path;
    let target = WorkerCoordinationStore::new(sql.path()).path;
    files::ensure_private_directory(sql.path())?;
    let body = format!(
        "{}\n{}\n",
        jsjson::stringify(&first)?,
        jsjson::stringify(&revision)?
    );
    files::write_atomic_private_file(&source, &body)?;
    files::write_atomic_private_file(&target, &body)?;
    sqlite::transition(sql.path(), "activate")?;
    let shared = Shared::new(Arc::new(ReadContext {
        state_dir: sql.path().into(),
    }));
    let seeded = shared.coordination.startup(&shared).unwrap().unwrap();
    {
        let startup = seeded.lock();
        compare(&startup, &History::open(v1.path())?)?;
        startup.db.execute_batch("CREATE TABLE probe(id INTEGER)")?;
    }
    drop(seeded);
    first["transactionId"] = Uuid::new_v4().to_string().into();
    first["events"][0]["summary"] = "reopened".into();
    append(&source, &jsjson::stringify(&first)?);
    shared
        .coordination
        .locked(sql.path(), &shared, |j| j.append(first))
        .unwrap();
    let expected = History::open(v1.path())?;
    shared.events(|advanced| {
        // The unpinned projection must advance in place after a durable write.
        advanced.db.prepare("SELECT * FROM probe")?;
        compare(advanced, &expected)
    })?;
    compare(&History::open(sql.path())?, &expected)
}

#[test]
fn suffix_requires_verified_prefix_and_keeps_absolute_lines_and_seen_ids() {
    let root = tempfile::tempdir().unwrap();
    let path = WorkerCoordinationStore::new(root.path()).path;
    fs::create_dir(path.parent().unwrap()).unwrap();
    let first = transaction();
    append(&path, &first);
    let history = History::open(root.path()).unwrap();
    // This temporary table is a probe of actual reuse, independent of
    // timings. A new full fold necessarily gets a new private database.
    history
        .db
        .execute_batch("CREATE TABLE probe(id INTEGER)")
        .unwrap();
    append(&path, &transaction());
    let history = History::refresh(root.path(), Some(history)).unwrap();
    history.db.prepare("SELECT * FROM probe").unwrap();
    append(&path, &first);
    let err = History::refresh(root.path(), Some(history)).err().unwrap();
    assert_eq!(err.line(), Some(3));
    assert_eq!(err.code(), "DUPLICATE_TRANSACTION_ID");
    let expected = WorkerCoordinationStore::new(root.path())
        .replay_copy()
        .unwrap_err();
    assert_eq!(err.to_string(), expected.to_string());
}

#[test]
fn replacement_overwrite_and_torn_tail_cannot_reuse_prefix() {
    let root = tempfile::tempdir().unwrap();
    let path = WorkerCoordinationStore::new(root.path()).path;
    fs::create_dir(path.parent().unwrap()).unwrap();
    for case in ["inode", "overwrite", "torn", "same-size", "truncated"] {
        let first = transaction();
        let second = transaction();
        let mut initial = format!("{first}\n");
        if case == "torn" {
            initial.push_str(&second)
        }
        fs::write(&path, &initial).unwrap();
        let history = History::open(root.path()).unwrap();
        history
            .db
            .execute_batch("CREATE TABLE probe(id INTEGER)")
            .unwrap();
        match case {
            "inode" => {
                let replacement = root.path().join("replacement");
                fs::write(&replacement, format!("{first}\n{second}\n")).unwrap();
                fs::rename(replacement, &path).unwrap();
            }
            "overwrite" => fs::write(&path, format!("{second}\n{first}\n")).unwrap(),
            "same-size" => fs::write(&path, format!("{second}\n")).unwrap(),
            "truncated" => fs::write(&path, "").unwrap(),
            _ => append(&path, ""),
        }
        let history = History::refresh(root.path(), Some(history)).unwrap();
        assert!(history.db.prepare("SELECT * FROM probe").is_err(), "{case}");
        append(&path, &second);
        let result = History::refresh(root.path(), Some(history));
        if case == "truncated" {
            assert!(result.is_ok());
            continue;
        }
        let e = result.err().unwrap();
        assert_eq!(e.code(), "DUPLICATE_TRANSACTION_ID");
        assert_eq!(e.line(), Some(if case == "same-size" { 2 } else { 3 }));
    }
}

#[test]
fn rejected_suffix_uses_absolute_diagnostics_even_for_discarded_fields() {
    let root = tempfile::tempdir().unwrap();
    let store = WorkerCoordinationStore::new(root.path());
    fs::create_dir(store.path.parent().unwrap()).unwrap();
    for bad in [
        " ",
        "{bad",
        r#"{"receipts":[{"result":{"schemaVersion":8}}]}"#,
        r#"{"subjects":[]}"#,
    ] {
        fs::write(&store.path, format!("{}\n", transaction())).unwrap();
        let history = History::open(root.path()).unwrap();
        append(&store.path, bad);
        let err = History::refresh(root.path(), Some(history)).err().unwrap();
        let expected = store.replay_copy().unwrap_err();
        assert_eq!(err.code(), expected.code());
        assert_eq!(err.line(), Some(2));
        assert_eq!(err.to_string(), expected.to_string());
    }
}

#[test]
fn report_summary_follows_reassignment_resolution_and_reordering() {
    let history = History::new().unwrap();
    let update = |id: &str, worker: &str, ordinal: u64, active: bool| {
        history.db.execute(
            "INSERT INTO events(id,worker,ordinal,active,pinned) VALUES(?,?,?,?,1)
             ON CONFLICT(id) DO UPDATE SET worker=excluded.worker,ordinal=excluded.ordinal,active=excluded.active",
            params![id,worker,ordinal,active]).unwrap();
        let actual: Vec<(String, u64, u64)> = history
            .db
            .prepare(SUMMARIES)
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let expected: Vec<(String, u64, u64)> = history
            .db
            .prepare(
                "SELECT worker,max(ordinal),sum(active AND pinned) FROM events GROUP BY worker",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(actual, expected);
    };
    update("one", "b", 9, true);
    update("two", "b", 4, false);
    update("one", "b", 3, false);
    update("two", "a", 9, true);
    update("one", "a", 9, true);
    update("two", "a", 10, false);
}

#[test]
fn borrowed_projection_matches_js_order_and_presence() {
    let row = jsjson::parse(r#"{"actor":{"name":"\ud800","9":1.0,"4":[1e-7,"𝄞"]},"subjectId":null,"operation":"test","extra":42}"#).unwrap();
    let keys = ["auditId", "operation", "actor", "subjectId", "occurredAt"];
    let prior = Value::Object(
        keys.iter()
            .filter_map(|&k| row.get(k).map(|v| (k.into(), v.clone())))
            .collect(),
    );
    assert_eq!(
        encode_fields(&row, &keys).unwrap(),
        jsjson::stringify(&prior).unwrap()
    );
}
