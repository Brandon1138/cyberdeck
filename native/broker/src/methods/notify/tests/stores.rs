use super::*;
const JOURNAL: &str = "orchestration/worker-coordination-v1.jsonl";

#[test]
fn attention_does_not_decode_unrelated_or_backlogged_reports() {
    let dir = fixture();
    let root = dir.path();
    let mut row = jsjson::parse(&fs::read_to_string(root.join(JOURNAL)).unwrap()).unwrap();
    row["subjects"][0]["lease"]["expiresAt"] = json!("2099-01-01T00:00:00.000Z");
    write(root, JOURNAL, &(jsjson::stringify(&row).unwrap() + "\n"));
    let feed = Feed::open(root);
    let history = feed
        .shared
        .coordination
        .startup(&feed.shared)
        .unwrap()
        .unwrap();
    // Poison only the private scratch projection beyond the scan boundary.
    // The durable input was validated above. A global decode would fail.
    {
        let history = history.lock();
        history.db.execute_batch("DELETE FROM events;
        INSERT INTO events(id,ordinal,worker,active,pinned,feed) VALUES ('foreign',1,'other',1,1,'bad');
        ").unwrap();
        for n in 1..=1001 {
            let event = json!({"workerId":WORKER,"ordinal":n,"eventId":format!("id{n}"),"kind":"PROGRESS","state":"active","continuation":"continuing","summary":"hello"});
            let body = if n == 1001 {
                "bad".into()
            } else {
                jsjson::stringify(&event).unwrap()
            };
            history.db.execute("INSERT INTO events(id,ordinal,worker,active,pinned,kind,severity,feed) VALUES(?,?,?,1,0,'PROGRESS','info',?)", rusqlite::params![format!("id{n}"),n,WORKER,body]).unwrap();
        }
    }
    let record = feed.arm(&source()["steps"][5]["params"]).unwrap();
    assert_eq!(record["coverage"]["captured"][0]["eventOrdinal"], 1001);
    let binding = feed
        .sources()
        .model
        .feed_binding(ACTOR, false)
        .unwrap()
        .unwrap();
    let captured = feed.capture(&record, &binding, 50).unwrap();
    assert_eq!(captured["signals"][0]["backlog"], true, "{captured}");
}

#[test]
fn startup_settlement_captures_container_receipt_once_or_records_gap() {
    for launch in [false, true] {
        let dir = fixture();
        let root = dir.path();
        let log = "orchestration/instructions.jsonl";
        let mut r = jsjson::parse(
            fs::read_to_string(root.join(log))
                .unwrap()
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        r["expectedTurn"] = 1.into();
        if launch {
            r["launch"] = true.into();
        }
        write(root, log, &(jsjson::stringify(&r).unwrap() + "\n"));
        let cat = "sessions/catalog.jsonl";
        let catalog = fs::read_to_string(root.join(cat)).unwrap();
        let mut out = String::new();
        for line in catalog.lines() {
            let mut item = jsjson::parse(line).unwrap();
            if item["record"]["id"] == WORKER {
                item["record"]["executor"] = "orbstack-container".into();
                item["record"]["generation"] = 1.into();
                item["record"]["provider"] = "codex".into();
            }
            out += &jsjson::stringify(&item).unwrap();
            out.push('\n');
        }
        write(root, cat, &out);
        let mut ledger = fixes()["succession"]["ledger"].clone();
        ledger["sessionId"] = WORKER.into();
        ledger["instructionTargets"][0]["instructionId"] = r["id"].clone();
        let mut receipt = ledger["turns"][0].clone();
        receipt["sessionId"] = WORKER.into();
        receipt["data"]["outcome"] = "completed".into();
        if !launch {
            write(root, "capture/source", "{}\n");
            receipt["data"]["nativeActivity"] = json!({"executionId":ACTOR,"generation":1,
                "sourceRoot":root.join("capture"),"path":root.join("capture/source"),"fromOffset":0,"throughOffset":3});
        }
        ledger["turns"][0] = receipt.clone();
        ledger["lastNativeTurn"] = receipt.clone();
        write(
            root,
            &format!("threads/turn-ledgers/{WORKER}.json"),
            &jsjson::stringify(&ledger).unwrap(),
        );
        write(
            root,
            "threads/semantic-transcript.jsonl",
            &(jsjson::stringify(&receipt).unwrap() + "\n"),
        );
        let feed = Feed::open(root);
        let recorder = store::AgentActivityStore::open_writable(&root.join("activity")).unwrap();
        *feed.shared.coordination.activity.lock() = Some(Some(recorder).into());
        let before = feed.shared.generation(Cache::Replay);
        for _ in 0..2 {
            feed.recover_pending_instructions().unwrap();
            feed.recover_launch_instructions().unwrap();
        }
        let iid = text(&r["id"]);
        assert_eq!(
            feed.instruction(iid).unwrap().unwrap()["status"],
            "completed"
        );
        let mut activity = feed.shared.coordination.activity.lock();
        let Some(store::ActivityRecorder::Available(recorder)) = activity.as_mut() else {
            panic!()
        };
        let page = recorder.read(iid, 0, 100).unwrap();
        let expected = if launch {
            "capture.gap"
        } else {
            "provider.turn"
        };
        assert_eq!(
            page.iter()
                .filter(|e| e["kind"] == expected
                    && (launch || e["outcome"] == "succeeded")
                    && e["instructionId"] == iid)
                .count(),
            1,
            "{page:?}"
        );
        assert_eq!(feed.shared.generation(Cache::Replay), before);
    }
}
