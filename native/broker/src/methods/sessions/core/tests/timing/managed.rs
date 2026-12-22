use super::*;
use sha2::{Digest, Sha256};

const BRIEF: &str = "Reply exactly READY ⛵";
const ANSWER: &str = "READY ⛵";

fn peer(root: &Path, provider: &str) -> Value {
    let mut r = retained(root);
    r["provider"] = provider.into();
    r["kind"] = "orchestrator".into();
    r["role"] = "orchestrator".into();
    r["initialInstructionId"] = Uuid::new_v4().to_string().into();
    r
}

fn rendered(core: &SessionCore, row: &Value) {
    let id = &row["id"];
    let instruction = &row["initialInstructionId"];
    let at = &row["createdAt"];
    store::InstructionStore::new(core.root()).put(&json!({
        "id":instruction,"messageId":instruction,"actorSessionId":Uuid::new_v4().to_string(),
        "targetSessionId":id,"message":BRIEF,"expectedTurn":1,"launch":true,
        "status":"rendered","createdAt":at,"updatedAt":at,"renderedAt":at
    }), &core.writers.evidence).unwrap();
    core.append(
        &json!({"sessionId":id,"kind":"prompt","source":"orchestrator","text":BRIEF,
        "data":{"initial":true,"instructionId":instruction,"expectedTurn":1}}),
    )
    .unwrap();
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn digest(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

// Files produced by the actor's private Stop hook or final ACP response writer.
fn receipt(root: &Path, row: &Value) -> (PathBuf, Value) {
    let id = text(&row["id"]);
    let native = Uuid::new_v4().to_string();
    let mut proof = json!({"sessionId":id,"nativeSessionId":native,"turn":1,"generation":1,
        "provider":row["provider"],"instructionId":row["initialInstructionId"],"requestSha256":digest(BRIEF)});
    let path = if row["provider"] == "grok" {
        let binding = json!({"id":id,"nativeSessionId":native,"cwd":root,"kind":"orchestrator",
            "model":"fixture","sandbox":"read-only","effort":null})
        .to_string();
        write(&root.join(format!("grok/bindings/{id}.json")), &binding);
        proof["bindingHash"] = digest(&binding).into();
        proof["completedAt"] = now().into();
        proof["stopReason"] = "end_turn".into();
        proof["text"] = ANSWER.into();
        proof["sha256"] = digest(ANSWER).into();
        root.join(format!("grok/bindings/{id}.json.turns/1.json"))
    } else {
        let path = root.join(format!(
            ".gemini/antigravity-cli/brain/{native}/.system_generated/logs/transcript_full.jsonl"
        ));
        let binding = json!({"sessionId":id,"nativeSessionId":native,"cwd":root,
            "transcriptPath":path,"observedAt":row["createdAt"]});
        write(
            &root.join(format!("threads/antigravity-conversations/{id}.json")),
            &binding.to_string(),
        );
        let question = format!(
            "<USER_REQUEST>\n{BRIEF}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>"
        );
        let first = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":question}).to_string()+"\n";
        proof["offset"] = first.len().into();
        let body = first + &json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","content":ANSWER}).to_string() + "\n";
        write(&path, &body);
        proof["step"] = 1.into();
        proof["cwd"] = json!(root);
        proof["transcriptPath"] = json!(path);
        proof["stoppedAt"] = now().into();
        proof["length"] = body.len().into();
        proof["sha256"] = digest(&body).into();
        root.join(format!("threads/antigravity-results/{id}/1.json"))
    };
    (path, proof)
}

fn check(core: &SessionCore, row: &Value) {
    let id = text(&row["id"]);
    let truth = core.worker_truth(id).unwrap();
    assert_eq!(truth["completedTurns"], 1, "{truth}");
    assert_eq!(truth["canonicalTurns"], 1);
    assert_eq!(truth["pendingInstructions"], 0);
    let ledger = core.ledger(id).unwrap();
    assert_eq!(ledger["turns"].as_array().unwrap().len(), 1);
    let first = &ledger["turns"][0];
    assert_eq!(first["text"], ANSWER);
    assert_eq!(first["source"], "provider");
    let data = &first["data"];
    assert_eq!(data["turnNumber"], 1);
    assert_eq!(data["transport"], "provider-native");
    assert_eq!(data["provider"], row["provider"]);
    assert_eq!(data["generation"], 1);
    assert_eq!(data["instructionId"], row["initialInstructionId"]);
    assert_eq!(
        data["semanticTurnId"],
        format!(
            "{}:{}:1",
            text(&row["provider"]),
            text(&data["nativeSessionId"])
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rendered_peer_waits_for_exact_evidence_through_redraw_and_replay() {
    for provider in ["antigravity", "grok"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let reg = registry(&root);
        let core = reg.sessions().unwrap();
        let row = peer(&root, provider);
        let id = text(&row["id"]);
        rendered(&core, &row);
        let s = core.registry().insert(row.clone(), true).unwrap();
        let terminal = Arc::new(Terminal::default());
        let epoch = core.registry().adopt(id, terminal.clone()).unwrap();
        core.registry().finish_initialization(id, true).unwrap();
        core.registry().persist(&s).await.unwrap();
        if provider == "antigravity" {
            terminal.emit("Reply exactly READY ⛵\r\nGenerating…\r\nREA");
            terminal.emit("\r⠹ Running hooks\x1b[2KDY ⛵\r\n");
        } else {
            terminal.emit("\x1b[2J\x1b[HGrok Build working\n");
            terminal.emit("\x1b[2J\x1b[HGrok Build response\n  READY ⛵\nGrok> ");
        }
        let stage = || core.stage(Stage::Reconcile, s.clone(), epoch);
        stage().await.unwrap();
        assert_eq!(core.worker_truth(id).unwrap()["pendingInstructions"], 1);
        assert_eq!(core.ledger(id).unwrap()["completedTurns"], 0);
        let input = CaptureWorkerTurns {
            session_id: id.into(),
            provider: provider.into(),
            turn_number: 1,
            cwd: text(&row["cwd"]).into(),
            created_at: text(&row["createdAt"]).into(),
            initial_instruction_id: Some(text(&row["initialInstructionId"]).into()),
            allow_fallback: Some(true),
            fallback_text: Some(ANSWER.into()),
            ..Default::default()
        };
        let sample = || core.sample(&input).unwrap().observation;
        assert_eq!(sample().native_fallback_allowed, Some(false));
        assert!(sample().turns.is_empty());
        let (file, good) = receipt(&root, &row);
        for (key, wrong) in [
            ("generation", json!(2)),
            ("provider", json!("codex")),
            ("sessionId", json!(Uuid::new_v4().to_string())),
            ("nativeSessionId", json!(Uuid::new_v4().to_string())),
            ("instructionId", json!(Uuid::new_v4().to_string())),
            ("requestSha256", json!(digest("other"))),
            ("turn", json!(2)),
        ] {
            let mut proof = good.clone();
            proof[key] = wrong;
            write(&file, &proof.to_string());
            assert!(
                sample().turns.is_empty(),
                "{provider} accepted foreign {key}"
            );
            stage().await.unwrap();
            assert_eq!(core.ledger(id).unwrap()["completedTurns"], 0, "{key}");
        }
        write(&file, &good.to_string());
        assert_eq!(sample().turns[0].text, ANSWER);
        core.begin_turns(&s, true);
        until(|| s.lock().completed_turns == 1).await;
        stage().await.unwrap();
        check(&core, &row);
        let mut mailbox = store::InstructionStore::new(&root);
        let instruction = text(&row["initialInstructionId"]);
        until(|| mailbox.get(instruction).unwrap().unwrap()["status"] == "completed").await;
        terminal.emit("\x1b[2JREADY ⛵\r\n");
        stage().await.unwrap();
        check(&core, &row);
        assert!(terminal.writes.lock().is_empty());
        terminal.exit();
        exited(core.registry(), id).await;
        core.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_first_answer_recovers_once_without_a_terminal() {
    for provider in ["antigravity", "grok"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let row = peer(&root, provider);
        {
            let reg = registry(&root);
            let core = reg.sessions().unwrap();
            rendered(&core, &row);
            core.shutdown().await.unwrap();
        }
        SessionStore::new(&root).put(&row).unwrap();
        let (file, good) = receipt(&root, &row);
        {
            let reg = registry(&root);
            let core = reg.sessions().unwrap();
            let id = text(&row["id"]);
            let s = core.registry().session(id).unwrap();
            assert!(s.lock().recovery_failure.is_some());
            assert!(
                core.assembly
                    .retry_initial_instruction_recovery(id)
                    .await
                    .is_err()
            );
            assert_eq!(core.ledger(id).unwrap()["completedTurns"], 0);
            write(&file, &good.to_string());
            core.assembly
                .retry_initial_instruction_recovery(id)
                .await
                .unwrap();
            check(&core, &row);
            let ledger = core.ledger(id).unwrap();
            for (key, value) in [
                ("generation", json!(2)),
                ("provider", json!("codex")),
                ("instructionId", json!(Uuid::new_v4().to_string())),
                ("transport", json!("terminal-replay-fallback")),
                ("turnNumber", json!(2)),
            ] {
                let mut other = ledger.clone();
                other["turns"][0]["data"][key] = value;
                assert!(crate::runtime::assembly::initial_receipt(&row, &other).is_none());
            }
            core.shutdown().await.unwrap();
        }
        for _ in 0..2 {
            let reg = registry(&root);
            let core = reg.sessions().unwrap();
            check(&core, &row);
            core.shutdown().await.unwrap();
        }
    }
}
