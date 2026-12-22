use super::*;
const WORKER: &str = "00000000-0000-4000-8000-000000000001";
const TIME: &str = "2026-12-15T00:00:00.000Z";

fn rows(path: &Path, name: &str, items: &[Value]) {
    let path = path.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let data = items
        .iter()
        .map(|row| format!("{}\n", jsjson::stringify(row).unwrap()))
        .collect::<String>();
    fs::write(path, data).unwrap();
}

fn fixture(path: &Path, scope: Value, scout: Option<Value>) {
    let mut record = json!({"id":WORKER,"provider":"cursor","cwd":"/work","sandbox":"read-only","createdAt":TIME,"updatedAt":TIME,"executionState":"exited","detached":true,"attachmentState":"detached","exitCode":0,"pid":0,"childIds":[],"pinned":true});
    if let Some(s) = scout {
        record["profile"] = json!("scout");
        record["scout"] = s
    }
    rows(
        path,
        "sessions/catalog.jsonl",
        &[
            json!({"eventId":ACTOR,"recordType":"session.snapshot","persistedAt":TIME,"record":record}),
        ],
    );
    let key = if scope["kind"] == "fleet" {
        "fleet"
    } else {
        "workspace:/outside"
    };
    rows(
        path,
        "orchestration/bindings.jsonl",
        &[
            json!({"key":key,"sessionId":ACTOR,"cwd":"/work","provider":"codex","sandbox":"read-only","scope":scope,
        "grant":{"subjectSessionId":ACTOR,"capabilities":["thread.read","thread.list"],"scope":scope},"createdAt":TIME,"updatedAt":TIME}),
        ],
    );
}

mod thread_list {
    use super::*;
    use crate::projection::shared::{Cache, Shared};

    fn id(n: usize) -> String {
        format!("10000000-0000-4000-8000-{n:012}")
    }

    fn snapshot(n: usize, created: &str) -> Value {
        json!({
            "eventId":id(n), "recordType":"session.snapshot", "persistedAt":TIME,
            "record":{
                "id":id(n), "provider":"codex", "cwd":"/outside", "sandbox":"read-only",
                "createdAt":created, "updatedAt":TIME, "executionState":"exited",
                "detached":true, "attachmentState":"detached", "exitCode":0, "pid":0,
                "childIds":[], "pinned":true
            }
        })
    }

    fn ids(page: &Value) -> Vec<&str> {
        page["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn eight_arrivals_at_799_move_to_page_zero_after_catalog_publication() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        fixture(root, json!({"kind":"fleet"}), None);
        let shared = Shared::new(Arc::new(ReadContext {
            state_dir: root.to_owned(),
        }));
        let agents = Agents::new(shared.clone());
        let records: Vec<_> = (0..807)
            .map(|n| snapshot(n, &format!("2026-12-14T00:00:00.{n:03}Z")))
            .collect();
        rows(root, "sessions/catalog.jsonl", &records[..799]);
        let first = json!({"actorSessionId":ACTOR,"cursor":0,"limit":16});
        let before = threads(&agents, &first).unwrap();
        assert_eq!(before["total"], 799);

        rows(root, "sessions/catalog.jsonl", &records);
        shared.invalidate(Cache::Catalog);
        let page = threads(&agents, &first).unwrap();
        let tail = threads(
            &agents,
            &json!({"actorSessionId":ACTOR,"cursor":799,"limit":16}),
        )
        .unwrap();
        assert_eq!(page["total"], 807);
        assert_eq!(page["nextCursor"], 16);
        assert_eq!(ids(&page), (791..807).rev().map(id).collect::<Vec<_>>());
        assert_eq!(ids(&tail), (0..8).rev().map(id).collect::<Vec<_>>());
        assert_eq!(tail["returned"], 8);
        assert!(tail.get("nextCursor").is_none());
        // The old nextCursor is an offset in the new list, so eight IDs repeat.
        let next = threads(
            &agents,
            &json!({"actorSessionId":ACTOR,"cursor":before["nextCursor"],"limit":16}),
        )
        .unwrap();
        assert_eq!(ids(&next)[..8], ids(&before)[8..]);
        assert_eq!(agents.retained_sessions().unwrap()[0]["id"], id(0));
    }

    #[test]
    fn scoped_pages_break_creation_ties_by_id_in_both_views() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        fixture(root, json!({"kind":"workspace","cwd":"/outside"}), None);
        let mut actor = snapshot(8, TIME);
        actor["record"]["id"] = json!(ACTOR);
        let mut hidden = snapshot(9, TIME);
        hidden["record"]["cwd"] = json!("/elsewhere");
        let records = [
            snapshot(4, "2026-12-14T00:00:00Z"),
            actor,
            snapshot(3, "2026-12-14T00:00:00.1Z"),
            snapshot(5, "2026-12-14T00:00:00.1001Z"),
            hidden,
            snapshot(1, "2026-12-14T00:00:00.100Z"),
            snapshot(2, "2026-12-14T00:00:00.100Z"),
        ];
        rows(root, "sessions/catalog.jsonl", &records);
        let agents = model(root);
        for view in ["status", "full"] {
            let page = |cursor: usize| {
                threads(
                    &agents,
                    &json!({"actorSessionId":ACTOR,"view":view,"cursor":cursor,"limit":2}),
                )
                .unwrap()
            };
            for (cursor, expected) in [
                (0, vec![5, 1]),
                (2, vec![2, 3]),
                (4, vec![4]),
                (5, vec![]),
                (99, vec![]),
            ] {
                let result = page(cursor);
                assert_eq!(result, page(cursor));
                assert_eq!(result["cursor"], cursor);
                assert_eq!(result["total"], 5);
                assert_eq!(result["returned"], expected.len());
                assert_eq!(
                    ids(&result),
                    expected.into_iter().map(id).collect::<Vec<_>>()
                );
                assert_eq!(
                    result.get("nextCursor").cloned(),
                    (cursor < 4).then(|| json!(cursor + 2))
                );
            }
            assert_eq!(
                page(0)["threads"][0].get("createdAt").is_some(),
                view == "full"
            );
        }
    }
}

#[test]
fn retry_fragments_then_advance_at_the_confirmed_cursor() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    fixture(root, json!({"kind":"fleet"}), None);
    let row = json!({"id":ACTOR,"cursor":1,"sessionId":WORKER,"occurredAt":TIME,"kind":"output","source":"provider","text":jsjson::parse(r#""雪\n\\\"\ud800\ufdd0d800""#).unwrap().as_str().unwrap().repeat(280),"data":{}});
    rows(
        root,
        "threads/semantic-transcript.jsonl",
        std::slice::from_ref(&row),
    );
    let model = model(root);
    let mut request = json!({"actorSessionId":ACTOR,"sessionId":WORKER,"maxBytes":1024});
    let mut whole = String::new();
    loop {
        let page = thread(&model, &request).unwrap();
        assert_eq!(thread(&model, &request).unwrap(), page);
        assert!(jsjson::stringify(&page).unwrap().len() <= 1024);
        whole.push_str(page["fragment"]["json"].as_str().unwrap());
        if page["nextCursor"] == 1 {
            break;
        }
        request["continuation"] = page["continuation"].clone();
        let mut bad = request.clone();
        bad["continuation"]["digest"] = json!("0".repeat(64));
        assert_eq!(
            thread(&model, &bad).unwrap_err().code,
            "STALE_THREAD_DETAIL"
        );
    }
    assert_eq!(jsjson::node_utf8(&whole), jsjson::stringify(&row).unwrap());
    let after = json!({"actorSessionId":ACTOR,"sessionId":WORKER,"afterCursor":1});
    assert_eq!(
        thread(&model, &after).unwrap(),
        json!({"events":[],"nextCursor":1})
    );
    assert_eq!(
        thread(&model, &request).unwrap_err().code,
        "STALE_THREAD_CURSOR"
    );
}

#[test]
fn scout_reads_only_the_copy_and_never_splits_utf8() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let original = format!("/other/scouts/{WORKER}");
    let scout_state = json!({"dropBoxPath":original,"reportPath":format!("{original}/card.md"),"evidencePath":format!("{original}/evidence.md"),
        "canary":{"status":"pending"},"terminalState":"budget_exhausted","reportState":"missing"});
    fixture(root, json!({"kind":"fleet"}), Some(scout_state));
    let dir = root.join("scouts").join(WORKER);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("evidence.md"), format!("{}雪", "a".repeat(255))).unwrap();
    std::os::unix::fs::symlink(dir.join("evidence.md"), dir.join("card.md")).unwrap();
    let model = model(root);
    let mut request =
        json!({"actorSessionId":ACTOR,"sessionId":WORKER,"artifact":"evidence","maxBytes":256});
    let page = scout(&model, &request).unwrap();
    assert_eq!(page["nextByte"], 255);
    request["afterByte"] = json!(255);
    assert_eq!(scout(&model, &request).unwrap()["text"], "雪");
    request["artifact"] = json!("card");
    assert!(scout(&model, &request).is_err());
    request["artifact"] = json!("trace");
    assert_eq!(scout(&model, &request).unwrap()["nextByte"], 255);
}

#[test]
fn workspace_grant_filters_after_notification_page_selection() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    fixture(root, json!({"kind":"workspace","cwd":"/outside"}), None);
    let pending=[WORKER,ACTOR].iter().enumerate().map(|(i,id)|json!({
        "schemaVersion":1,"recordId":id,"recordType":"orchestrator-notification.append","persistedAt":TIME,
        "notification":{"schemaVersion":1,"id":id,"controllerId":"orchestrator:workspace:/outside","cursor":i+1,"kind":"intervention","severity":"critical",
        "summary":"input\nrequired","sessionId":id,"createdAt":TIME,"wakeEligible":true}
    })).collect::<Vec<_>>();
    rows(
        root,
        "orchestration/orchestrator-notifications-v1.jsonl",
        &pending,
    );
    let model = model(root);
    let request = json!({"actorSessionId":ACTOR,"limit":1});
    let first = notifications(&model, &request).unwrap();
    assert_eq!(first["notifications"], json!([]));
    assert_eq!(first["nextCursor"], 1);
    assert_eq!(first["pending"], 2);
    let second = notifications(&model, &json!({"actorSessionId":ACTOR,"cursor":1})).unwrap();
    assert_eq!(second["notifications"][0]["id"], ACTOR);
    assert_eq!(
        peek(&model, &request).unwrap()["notice"]["inline"]["summary"],
        "input required"
    );
    assert_eq!(threads(&model, &request).unwrap()["total"], 0);
    assert_eq!(
        thread(&model, &json!({"actorSessionId":ACTOR,"sessionId":WORKER}))
            .unwrap_err()
            .code,
        "CAPABILITY_DENIED"
    );
}

#[test]
fn oldest_directed_handoff_repeats_until_an_explicit_write() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    fixture(root, json!({"kind":"fleet"}), None);
    let original: Value = jsjson::parse(include_str!(
        "../../../../tests/fixtures/store/ts/expected.json"
    ))
    .unwrap();
    let mut handoff = original["coordination"]["handoffs"][0].clone();
    handoff["state"] = json!("pending");
    handoff.as_object_mut().unwrap().shift_remove("consumedAt");
    let mut newer = handoff.clone();
    newer["issuedAt"] = json!("2026-12-15T00:00:01.000Z");
    newer["handoffId"] = json!(WORKER);
    let mut other = handoff.clone();
    other["recipient"]["controllerId"] = json!("orchestrator:other");
    other["handoffId"] = json!(ACTOR);
    rows(
        root,
        "orchestration/worker-coordination-v1.jsonl",
        &[
            json!({"schemaVersion":1,"recordType":"worker-coordination.transaction","transactionId":ACTOR,"persistedAt":TIME,
        "subjects":[],"events":[],"checkpoints":[],"audits":[],"receipts":[],"liveness":[],"handoffs":[other,newer,handoff]}),
        ],
    );
    let before = snapshot(root);
    let model = model(root);
    let p = json!({"actorSessionId":ACTOR});
    let page = events(&model, &p).unwrap();
    assert_eq!(page["handoffs"][0]["handoffId"], handoff["handoffId"]);
    assert_eq!(page["handoffsHaveMore"], true);
    assert_eq!(page["handoffs"].as_array().unwrap().len(), 1);
    assert_eq!(events(&model, &p).unwrap(), page);
    assert_eq!(before, snapshot(root));
}

#[test]
fn interrupted_jobs_reconcile_in_memory_only() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let record = json!({"id":WORKER,"correlationId":ACTOR,"request":{"provider":"codex","sandbox":"read-only","cwd":"/work","instruction":"inspect"},
        "lifecycle":{"status":"running","startedAt":TIME},"createdAt":TIME,"updatedAt":TIME});
    let envelope = json!({"eventId":ACTOR,"persistedAt":TIME,"recordType":"job.snapshot","state":{"record":record,"idempotencyKey":"job"}});
    rows(
        root,
        "control-plane/jobs.jsonl",
        std::slice::from_ref(&envelope),
    );
    fs::write(
        root.join("config.json"),
        r#"{"concurrency":{"maxConcurrentJobs":3},"budget":{"maxJobs":9}}"#,
    )
    .unwrap();
    let before = snapshot(root);
    let m = model(root);
    let p = json!({});
    assert_eq!(
        jobs(&m, &p).unwrap()[0]["record"]["lifecycle"]["status"],
        "interrupted"
    );
    assert_eq!(
        reconciliation(&m, &p).unwrap()["findings"][0]["subject"],
        WORKER
    );
    assert_eq!(queue(&m, &p).unwrap()["limits"]["maxConcurrentJobs"], 3);
    assert_eq!(budget(&m, &p).unwrap()["declaration"]["maxJobs"], 9);
    assert_eq!(before, snapshot(root));
    rows(
        root,
        "control-plane/jobs.jsonl",
        &[envelope.clone(), envelope],
    );
    assert_eq!(
        jobs(&model(root), &p).unwrap_err().code,
        "DUPLICATE_EVENT_ID"
    );
}

#[test]
#[ignore = "uses the TypeScript Strigoi packet writer"]
fn strigoi_index_proofs_and_source_bytes_match_ts() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let expected:Value=jsjson::parse_slice(&node(r#"
        import {ArtifactStore} from './src/persistence/artifact-store.ts';
        import {StrigoiPackets} from './src/persistence/strigoi-packets.ts';
        import {StrigoiStore} from './src/persistence/strigoi-store.ts';
        import {generate,resident,at} from './scripts/bench-state-fixtures.ts';
        const root=process.argv[1];
        await generate(root,{threads:4,snapshots:4,coordinationMiB:0,instructions:0,bindings:1});
        const packets=new StrigoiPackets(new ArtifactStore(root));
        const author={sessionId:resident.sessionId,generation:1,incarnation:1};
        const sources=await packets.copy({kind:"turn",id:"turn",revision:"1"},"雪".repeat(29000),[resident.sessionId]);
        const reference=await packets.write(author,'handoff',sources,at);
        await new StrigoiStore(root).compareAndSwap(0,'start',{schemaVersion:1,revision:1,desired:'enabled',selection:{provider:'codex',model:'test',cwd:resident.cwd},
            activeBinding:resident,activeGeneration:1,incarnation:1,retainedSessionIds:[resident.sessionId],latestPacket:reference,updatedAt:at});
        const pages=[];let cursor;
        do{const page=await packets.read(reference,cursor);pages.push(page);cursor=page.nextCursor}while(cursor);
        console.log(JSON.stringify({reference,pages}));
    "#,&[root.to_str().unwrap()])).unwrap();
    let before = snapshot(root);
    let m = model(root);
    let mut input = json!({"actorSessionId":WORKER,"packet":expected["reference"]});
    let pages = expected["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 3);
    for page in pages {
        let got = packet(&m, &input).unwrap();
        assert_eq!(got["nextCursor"], page["nextCursor"]);
        assert_eq!(got, page.clone());
        if let Some(cursor) = got.get("nextCursor") {
            input["cursor"] = cursor.clone();
            let mut bad = input.clone();
            bad["cursor"] = json!("v2:e30");
            assert_eq!(
                packet(&m, &bad).unwrap_err().message,
                "STRIGOI_INVALID_CURSOR"
            );
        }
    }
    input["packet"]["coverageId"] = json!("different");
    assert_eq!(
        packet(&m, &input).unwrap_err().message,
        "STRIGOI_UNKNOWN_PACKET"
    );
    assert_eq!(before, snapshot(root));
}

#[test]
fn legacy_worker_catch_up_never_delivers_a_completed_turn() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    fixture(root, json!({"kind":"fleet"}), None);
    let path = root.join("sessions/catalog.jsonl");
    let mut row: Value = jsjson::parse_slice(&fs::read(path).unwrap()).unwrap();
    row["record"]["parentSessionId"] = json!(ACTOR);
    rows(root, "sessions/catalog.jsonl", &[row]);
    let input = json!({"actorSessionId":ACTOR});
    let before = snapshot(root);
    let m = model(root);
    let page = events(&m, &input).unwrap();
    assert_eq!(page["state"][0]["controllerId"], "orchestrator:fleet");
    let page = notifications(&m, &input).unwrap();
    assert_eq!(page["pending"], 1);
    assert_eq!(page["notifications"][0]["completionTarget"], 1);
    assert_eq!(
        page["notifications"][0]["dedupeKey"],
        format!("settled:{WORKER}:terminal")
    );
    assert_eq!(page, notifications(&m, &input).unwrap());
    assert_eq!(before, snapshot(root));

    let mut row = json!({"id":ACTOR,"cursor":1,"sessionId":WORKER,"occurredAt":TIME,"kind":"turn","source":"provider","text":"done","data":{"turnNumber":1,"semanticTurnId":"cursor:one"}});
    // TS validates the transport on the rebuilt receipt before publishing it.
    rows(
        root,
        "threads/semantic-transcript.jsonl",
        std::slice::from_ref(&row),
    );
    assert_eq!(
        peek(&model(root), &input).unwrap_err().code,
        "WORKER_LEDGER_INVALID"
    );
    row["data"]["transport"] = json!("terminal-replay-fallback");
    rows(root, "threads/semantic-transcript.jsonl", &[row]);
    let before = snapshot(root);
    let m = model(root);
    assert_eq!(peek(&m, &input).unwrap()["notice"]["pending"], 2);
    assert_eq!(
        notifications(&m, &input).unwrap_err().code,
        "METHOD_NOT_FOUND"
    );
    assert_eq!(before, snapshot(root));
}

#[test]
#[ignore = "uses B1's TypeScript fixture builder, set R3B_DEFAULT_FIXTURE=1 for the large copy"]
fn bench_inbox_catch_up() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let shape = if std::env::var("R3B_DEFAULT_FIXTURE").as_deref() == Ok("1") {
        "default"
    } else {
        "small"
    };
    let data: Value = jsjson::parse_slice(&node(
        r#"
        import {withFixture} from './scripts/bench-broker-port/fixture.ts';
        import {cp} from 'node:fs/promises';
        await withFixture(process.argv[2], async ({state},fixture) => {
            await cp(state, process.argv[1], {recursive:true});
            console.log(JSON.stringify(fixture));
        });
    "#,
        &[root.to_str().unwrap(), shape],
    ))
    .unwrap();
    eprintln!("{} bytes, {}", data["bytes"], data["journals"]);
    let workers = data["shape"]["threads"].as_u64().unwrap() - 2;
    let pending = workers.min(200);
    let dropped = workers - pending;
    let p = json!({"actorSessionId":"00000000-0000-4000-8000-000000000000","limit":50});
    let start = std::time::Instant::now();
    let m = model(root);
    let result = notifications(&m, &p).unwrap();
    eprintln!("Cold notification handler {:?}", start.elapsed());
    assert_eq!(result["pending"], pending);
    assert_eq!(result["dropped"], dropped);
    assert_eq!(result["nextCursor"], dropped + pending.min(50));
    assert_eq!(peek(&m, &p).unwrap()["cursor"], workers);
    assert_eq!(threads(&m, &p).unwrap()["total"], workers + 1);
    let page = events(&m, &p).unwrap();
    assert_eq!(page["stateTruncated"], true);
    assert_eq!(
        page["nextCursor"],
        data["journals"]["coordination"]["events"]
    );
    assert_eq!(page["returned"], 0);
    let all = events(
        &m,
        &json!({"actorSessionId":p["actorSessionId"],"view":"all"}),
    )
    .unwrap();
    assert_eq!(all["returned"], 20);
    assert_eq!(all["nextCursor"], 20);
    assert_eq!(all["hasMore"], true);
    assert!(
        !root
            .join("orchestration/orchestrator-notifications-v1.jsonl")
            .exists()
    );
}

#[test]
fn recover_scout_card_without_promoting_unverified_headless_runs() {
    for headless in [false, true] {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let drop = root.join("scouts").join(WORKER);
        fs::create_dir_all(&drop).unwrap();
        let report = drop.join("card.md");
        let scout_state = json!({"dropBoxPath":drop,"reportPath":report,"canary":{"status":"verified","verifiedAt":TIME},"reportState":"missing",
            "transport":if headless{"headless-stream-json"}else{"interactive-pty"}});
        fixture(root, json!({"kind":"fleet"}), Some(scout_state));
        fs::write(&report, "QUESTION\nReady?\nVERDICT\nSUPPORTED\nBASIS\ndirect source\nFINDING\nResult from copy\nEVIDENCE\n- checked\nCOVERAGE\nfixture\n").unwrap();
        let before = snapshot(root);
        let page = threads(&model(root), &json!({"actorSessionId":ACTOR,"view":"full"})).unwrap();
        let row = &page["threads"][0];
        assert_eq!(row["scout"]["reportState"], "complete");
        if headless {
            assert!(row["scout"].get("terminalState").is_none());
            assert_eq!(row["truth"]["completedTurns"], 0);
            assert_eq!(row["truth"]["taskOutcome"], "unknown");
        } else {
            assert_eq!(row["scout"]["terminalState"], "complete");
            assert_eq!(row["truth"]["completedTurns"], 1);
            assert_eq!(row["truth"]["taskOutcome"], "succeeded");
            assert_eq!(row["latestPreview"], "Result from copy");
        }
        assert_eq!(before, snapshot(root));
    }
}

#[test]
fn raw_params_and_deep_thread_data_keep_js_spelling() {
    use serde_json::value::RawValue;
    let temp = tempdir().unwrap();
    let root = temp.path();
    fixture(root, json!({"kind":"fleet"}), None);
    let nested = format!("{}1{}", "[".repeat(4096), "]".repeat(4096));
    let line = format!(
        r#"{{"id":"{ACTOR}","cursor":1e0,"sessionId":"{WORKER}","occurredAt":"{TIME}","kind":"output","source":"provider","data":{{"n":9007199254740993,"raw":"\udc00","deep":{nested}}}}}"#
    );
    fs::create_dir(root.join("threads")).unwrap();
    fs::write(
        root.join("threads/semantic-transcript.jsonl"),
        format!("{line}\n"),
    )
    .unwrap();
    let model = model(root);
    let params = RawValue::from_string(format!(r#"{{"actorSessionId":"{ACTOR}","sessionId":"{WORKER}","maxBytes":65536.0,"extra":{nested}}}"#)).unwrap();
    let page = jsjson::Document(thread(&model, params.as_ref()).unwrap());
    assert_eq!(page["nextCursor"], 1);
    let bytes = jsjson::stringify(&page).unwrap();
    assert!(bytes.contains(r#""n":9007199254740992,"raw":"\udc00""#));
    assert!(bytes.contains(&nested));
    let invalid = RawValue::from_string(format!(
        r#"{{"actorSessionId":"{ACTOR}","kinds":[{nested}]}}"#
    ))
    .unwrap();
    assert_eq!(
        events(&model, invalid.as_ref()).unwrap_err().code,
        "INVALID_REQUEST"
    );
}

#[test]
fn raw_wave_id_counts_a_lone_unit_once_and_errors_escape_it_inside_json() {
    use serde_json::value::RawValue;
    let raw = RawValue::from_string(format!(
        r#"{{"actorSessionId":"{ACTOR}","waveId":"{}\ud800"}}"#,
        "x".repeat(255)
    ))
    .unwrap();
    let parsed = params::parse("agent.worker.events", raw.as_ref()).unwrap();
    assert!(
        jsjson::stringify(&parsed["waveId"])
            .unwrap()
            .ends_with(r#"\ud800""#)
    );
    let raw = RawValue::from_string(r#"{"\ud800":1}"#.to_owned()).unwrap();
    let error = params::parse("strigoi.inspect", raw.as_ref()).unwrap_err();
    assert!(error.message.contains(r#""\ud800""#));
    let issues = jsjson::parse(&error.message).unwrap();
    assert_eq!(
        jsjson::stringify(&issues[0]["keys"]).unwrap(),
        r#"["\ud800"]"#
    );
}
