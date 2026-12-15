use cyberdeck_broker::{jsjson, store::*};
use serde_json::{Value, json};
use std::fs;

fn expected() -> Value {
    jsjson::parse(include_str!("fixtures/store/ts/expected.json")).unwrap()
}

#[test]
fn hydrated_snapshot_matches_ts_dirty_merge_and_numeric_spellings() -> Result<()> {
    let ts = expected();
    for case in ts["rebuilds"].as_array().unwrap() {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let id = case["sessionId"].as_str().unwrap();
        let body = case["body"].as_str().unwrap();
        fs::create_dir(root.join("threads"))?;
        let file = root.join("threads/semantic-transcript.jsonl");
        fs::write(&file, format!("{body}\n"))?;
        let mut store = ThreadTranscriptStore::new(root);
        if let Some(message) = case["message"].as_str() {
            let error = store.init().unwrap_err();
            assert_eq!(error.code(), "WORKER_LEDGER_INVALID");
            assert_eq!(error.to_string(), message);
            assert!(store.read_completion_ledger(id).is_err());
            // A failed hydration never publishes even a partial metadata snapshot.
            fs::write(&file, "")?;
            assert_eq!(store.latest_cursor()?, 0);
        } else {
            let actual = store.read_completion_ledger(id)?;
            assert_eq!(actual, case["ledger"]);
            assert_eq!(actual["completedTurns"], 1);
            assert_eq!(actual["instructionTargets"][0]["expectedTurn"], 1);
        }
        assert!(!root.join("threads/turn-ledgers").exists());
    }
    Ok(())
}

#[test]
fn clean_merge_does_not_validate_a_write_ts_would_skip() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let id = "10000000-0000-4000-8000-000000000001";
    let dir = root.join("threads/turn-ledgers");
    fs::create_dir_all(&dir)?;
    let stored = include_str!(
        "fixtures/store/rust/threads/turn-ledgers/10000000-0000-4000-8000-000000000001.json"
    );
    let stored = stored
        .replace("\"turnNumber\":1", "\"turnNumber\":1.0")
        .replace("\"expectedTurn\":1", "\"expectedTurn\":1e0");
    fs::write(dir.join(format!("{id}.json")), &stored)?;
    let event = include_str!("fixtures/store/rust/threads/semantic-transcript.jsonl")
        .replace("2026-12-15T01:02:03.456Z\"}}", "bad\"}}");
    fs::write(root.join("threads/semantic-transcript.jsonl"), event)?;
    let mut store = ThreadTranscriptStore::new(root);
    let merged = store.read_completion_ledger(id)?;
    // The watermark is not part of TS's dirty predicate.
    assert_eq!(merged["providerOccurredThrough"], "bad");
    assert_eq!(merged["turns"].as_array().unwrap().len(), 1);
    assert!(store.rejected_ledgers.is_empty());
    assert_eq!(fs::read_to_string(dir.join(format!("{id}.json")))?, stored);
    Ok(())
}

#[test]
fn date_parse_fences_and_receipt_completion_are_independent_of_zod() -> Result<()> {
    let e = expected();
    let case = &e["minute"];
    let mut index = InstructionTargetIndex::default();
    let candidates = case["candidates"].as_array().unwrap();
    index.restore("a", candidates);
    assert_eq!(json!(index.read("a")), case["ledger"]["instructionTargets"]);
    assert_eq!(
        indexed_instruction_receipt(&case["record"], &case["ledger"]).unwrap(),
        case["receipt"]
    );
    let mut target = candidates[0].clone();
    target["renderedAt"] = "2026-12-15T12:00:00Z".into();
    target["expectedTurn"] = json!(1.0);
    index.restore("b", &[target.clone()]);
    let mut ledger = case["ledger"].clone();
    ledger["instructionTargets"] = json!([target]);
    assert_eq!(
        indexed_instruction_receipt(&case["record"], &ledger).unwrap()["completedAt"],
        "2026-12-15T12:01Z"
    );
    ledger["turns"][0]["data"]["outcome"] = "cancelled".into();
    assert_eq!(
        indexed_instruction_receipt(&case["record"], &ledger).unwrap()["status"],
        "cancelled"
    );
    for invalid in [json!(1.125), json!(0), json!(9007199254740992_u64)] {
        target["expectedTurn"] = invalid;
        index.restore("c", &[target.clone()]);
    }
    assert!(index.read("c").is_empty());
    assert_eq!(index.read("b")[0]["expectedTurn"], 1);
    Ok(())
}

#[test]
fn deeply_nested_thread_extensions_survive_rebuild_and_page_reads() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let id = "10000000-0000-4000-8000-000000000001";
    let deep = format!("{}null{}", "[".repeat(8192), "]".repeat(8192));
    let event = include_str!("fixtures/store/rust/threads/semantic-transcript.jsonl");
    let target = format!(
        r#"{{"instructionId":"done","expectedTurn":1,"renderedAt":"2026-12-15T00:00:00Z","extra":{deep}}}"#
    );
    let extra =
        format!(r#""instructionTargets":[{target}],"receiptOriginalLength":{deep},"turnNumber":1"#);
    let event = event.replace(r#""turnNumber":1"#, &extra).replace(
        r#""text":"done""#,
        &format!(r#""text":"{}""#, "x".repeat(6001)),
    );
    fs::create_dir(dir.path().join("threads"))?;
    fs::write(dir.path().join("threads/semantic-transcript.jsonl"), event)?;
    let mut store = ThreadTranscriptStore::new(dir.path());
    let ledger = jsjson::Document(store.read_completion_ledger(id)?);
    assert_eq!(stringify(&ledger["instructionTargets"][0])?, target);
    let page = jsjson::Document(store.read(id, 0, 1)?);
    assert_eq!(
        stringify(&page["events"][0]["data"]["receiptOriginalLength"])?,
        deep
    );
    assert_eq!(ledger["turns"][0]["text"].as_str().unwrap().len(), 6001);
    let rendered = jsjson::document(&format!(
        r#"{{"sessionId":"a","kind":"instruction","data":{{"instructionState":"rendered","instructionId":{deep}}}}}"#
    ))?;
    let mut index = InstructionTargetIndex::default();
    index.observe(&rendered);
    assert!(index.read("a").is_empty());
    Ok(())
}
