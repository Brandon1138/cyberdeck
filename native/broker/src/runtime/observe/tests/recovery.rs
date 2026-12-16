use super::*;
use crate::store::jobs::Sources;
use std::os::unix::fs::symlink;

#[test]
fn incomplete_lines_and_limits() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("log");
    let body = "x".repeat(65535) + "🦀\r\n";
    fs::write(&path, body.clone() + "half").unwrap();
    let end = native_source_lines(root, &path, 0, |start, end, line| {
        assert_eq!(start, 0);
        assert_eq!(end as usize, body.len());
        assert_eq!(line, body.trim_end_matches('\n'));
        Ok(true)
    })
    .unwrap();
    assert_eq!(end as usize, body.len());
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b" done\n")
        .unwrap();
    assert_eq!(
        native_source_lines(root, &path, end, |start, _, line| {
            assert_eq!(start, end);
            assert_eq!(line, "half done");
            Ok(true)
        })
        .unwrap(),
        end + 10
    );
    fs::write(&path, vec![b'x'; 1024 * 1024 + 1]).unwrap();
    assert_eq!(
        native_source_lines(root, &path, 0, |_, _, _| unreachable!())
            .unwrap_err()
            .code(),
        "ACTIVITY_SOURCE_FRAME_LIMIT"
    );
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(512 * 1024 * 1024 + 1)
        .unwrap();
    assert_eq!(
        native_source_lines(root, &path, 0, |_, _, _| unreachable!())
            .unwrap_err()
            .code(),
        "ACTIVITY_SOURCE_LIMIT"
    );
}

#[test]
fn containment_and_ambiguous_bindings() {
    let mut f = Fixture::new(CODEX);
    let root = f.source.state_root(text(&f.session["id"])).unwrap();
    let outside = f.tmp.path().join("outside");
    fs::write(&outside, "foreign").unwrap();
    assert!(open_contained_source(&root, &outside).is_err());
    assert!(open_contained_source(&root, &root).is_err());
    assert!(open_contained_source(&root, &root.join("../outside")).is_err());
    symlink(f.tmp.path(), root.join("link")).unwrap();
    assert!(open_contained_source(&root, &root.join("link/outside")).is_err());
    symlink(&outside, &f.path).unwrap();
    assert!(open_contained_source(&root, &f.path).is_err());
    assert_eq!(native_failure(&f.read().unwrap_err()).status, "conflict");
    fs::remove_file(&f.path).unwrap();
    assert_eq!(native_failure(&f.read().unwrap_err()).status, "missing");
    f.append("{");
    assert_eq!(native_failure(&f.read().unwrap_err()).status, "unbound");
    fs::remove_file(&f.path).unwrap();
    f.step(0);
    let duplicate = f.path.with_file_name("other.jsonl");
    fs::copy(&f.path, &duplicate).unwrap();
    let error = f.read().unwrap_err();
    assert_eq!(
        native_failure(&error),
        NativeFailure {
            status: "conflict",
            reason: "NATIVE_CONVERSATION_UNBOUND"
        }
    );
    assert!(!f.binding().exists());
    fs::remove_file(&duplicate).unwrap();
    f.read().unwrap();
    f.session["execution"]["executionId"] = INSTRUCTION.into();
    assert_eq!(native_failure(&f.read().unwrap_err()).status, "conflict");
    f.session["execution"]["workerId"] = INSTRUCTION.into();
    assert_eq!(f.read().unwrap_err().code(), "NATIVE_EXECUTION_UNBOUND");
}

#[test]
fn exact_boundaries_tied_timestamps_and_negative_receipts() {
    let mut f = Fixture::new(CODEX);
    f.step(0);
    f.step(1);
    f.step(2);
    let batch = f.source.refresh(&f.session, None).unwrap();
    let ledger = json!({"completedTurns":2,"lastNativeTurn":{"data":{"transport":"provider-native",
        "provider":"codex","nativeActivityId":"turn_aborted:two","semanticTurnId":"codex:engine-abort"}}});
    let observed = batch.prepare(&ledger, 3).unwrap();
    assert_eq!(observed.observation["turns"][0]["providerTurnId"], "three");
    assert!(observed.running.is_none());
    let last = json!({"completedTurns":3,"lastNativeTurn":{"data":{"transport":"provider-native",
        "provider":"codex","nativeSessionId":batch.source.native_session_id,"semanticTurnId":"codex:three"}}});
    let prepared = batch.prepare(&last, 4).unwrap();
    assert_eq!(prepared.observation["turns"], json!([]));
    assert_eq!(prepared.observation["nativeActivity"], "working");
    let (interval, n) = prepared.running.unwrap();
    assert_eq!(interval["providerTurnId"], "four");
    assert_eq!(n, 4);
    fs::write(&f.path, text(&f.case["steps"][0]["chunk"])).unwrap();
    let replaced = f
        .source
        .refresh(&f.session, None)
        .unwrap()
        .prepare(&last, 4)
        .unwrap();
    assert_eq!(
        replaced.observation["nativeSourceReason"],
        "NATIVE_COMPLETION_BOUNDARY_MISSING"
    );
    assert_eq!(replaced.observation["turns"], json!([]));
    assert!(replaced.running.is_none());
}

#[test]
fn torn_claude_clear_and_hook_rebinding() {
    let mut f = Fixture::new(CLAUDE);
    f.step(0);
    let first = f.read().unwrap();
    assert_eq!(first["turns"], json!([]));
    let clear = r#"{"type":"user","message":{"content":[{"text":" <command-name>/clear</command-name>"}]}}"#;
    f.append(clear);
    assert_eq!(f.read().unwrap(), first);
    f.append("\n");
    assert_eq!(f.read().unwrap_err().code(), "NATIVE_CONVERSATION_CLEARED");
    let root = f.source.state_root(text(&f.session["id"])).unwrap();
    let hook = root.join("cyberdeck-native-binding.json");
    let mut binding = json!({"nativeSessionId":INSTRUCTION,"relativePath":"../other.jsonl"});
    fs::write(&hook, bytes(&binding)).unwrap();
    assert_eq!(f.read().unwrap_err().code(), "NATIVE_BINDING_CONFLICT");
    let relative = format!(".claude/projects/-workspace/{INSTRUCTION}.jsonl");
    binding["relativePath"] = relative.clone().into();
    fs::write(&hook, bytes(&binding)).unwrap();
    fs::write(root.join(&relative), "").unwrap();
    let next = f.read().unwrap();
    assert_eq!(next["nativeSessionId"], INSTRUCTION);
    assert!(next.get("model").is_none());
    assert_eq!(next["nativeActivity"], "unknown");
    fs::write(
        root.join(relative),
        bytes(&json!({"sessionId":"other"})) + "\n",
    )
    .unwrap();
    assert_eq!(f.read().unwrap_err().code(), "NATIVE_BINDING_CONFLICT");
}

#[test]
fn fallback_requires_explicit_absence_and_unclaimed_ordinal() {
    let mut f = Fixture::new(CODEX);
    let ledger = json!({"completedTurns":0});
    let input = &f.case["input"];
    for status in ["missing", "source-error", "unbound", "conflict"] {
        let failure = NativeFailure {
            status,
            reason: "reason",
        };
        let host = unavailable_host(input, &ledger, false, failure, None, "now");
        let guest = unavailable_container(&f.session, input, Some(&ledger), failure, "now");
        for result in [host, guest] {
            assert_eq!(result["nativeFallbackAllowed"], status == "missing");
            assert_eq!(
                list(&result["turns"]).len(),
                usize::from(status == "missing")
            );
        }
        assert_eq!(
            unavailable_host(input, &ledger, true, failure, None, "now")["turns"],
            json!([])
        );
        assert_eq!(
            unavailable_container(&f.session, input, None, failure, "now")["nativeSourceReason"],
            "NATIVE_LEDGER_READ_ERROR"
        );
    }
    let mut bootstrap = input.clone();
    bootstrap["allowCodexBootstrap"] = true.into();
    assert_eq!(
        unavailable_host(
            &bootstrap,
            &ledger,
            false,
            NativeFailure {
                status: "missing",
                reason: "absent"
            },
            None,
            "now"
        )["turns"],
        json!([])
    );
    f.step(0);
    f.append("{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n");
    assert_eq!(f.read().unwrap_err().code(), "NATIVE_FINAL_INVALID");
}

#[derive(Default)]
struct Recorder {
    events: Vec<Value>,
    broken: bool,
}
impl AgentActivityPort for Recorder {
    fn append(&mut self, v: Value) -> Result<()> {
        check(!self.broken, "disk-full")?;
        self.events.push(v);
        Ok(())
    }
    fn read(&mut self, _: &str, _: u64, _: usize) -> Result<Vec<Value>> {
        Ok(self.events.clone())
    }
}

#[test]
fn cursor_commits_after_append_and_refuses_changed_prefix_even_with_growth() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("log");
    let directory = tmp.path().join("cursors");
    let mut recorder = Recorder {
        broken: true,
        ..Recorder::default()
    };
    let raw =
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"call_id\":\"a\"}}\n";
    fs::write(&path, raw.to_owned() + "half").unwrap();
    let mut cursor = NativeActivityCursor::new(&directory);
    let clock = Sources::default();
    let mut interval =
        json!({"sourceRoot":tmp.path(),"path":path,"fromOffset":0,"throughOffset":raw.len()+4});
    let mut run = |recorder: &mut Recorder, v: &Value, attr: &Value| {
        cursor.collect(
            v,
            &mut Collector {
                source_id: "x",
                provider: "codex",
                attribution: attr,
                recorder,
                clock: &clock,
            },
            codex_activity,
        )
    };
    let attr = json!({"runId":"x"});
    assert_eq!(
        run(&mut recorder, &interval, &attr).unwrap_err().code(),
        "disk-full"
    );
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    recorder.broken = false;
    assert_eq!(run(&mut recorder, &interval, &attr).unwrap(), 1);
    let cursor_path = fs::read_dir(&directory)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let before = fs::read_to_string(&cursor_path).unwrap();
    assert_eq!(jsjson::parse(&before).unwrap()["offset"], raw.len());
    assert_eq!(
        run(
            &mut recorder,
            &interval,
            &json!({"runId":"x","providerTurnId":"late"})
        )
        .unwrap(),
        0
    );
    assert_eq!(
        run(&mut recorder, &interval, &json!({"runId":"other"}))
            .unwrap_err()
            .code(),
        "ACTIVITY_ATTRIBUTION_CONFLICT"
    );
    let modified = raw.replace("\"a\"", "\"b\"") + "half\n";
    fs::write(&path, &modified).unwrap();
    interval["throughOffset"] = modified.len().into();
    assert_eq!(
        run(&mut recorder, &interval, &attr).unwrap_err().code(),
        "ACTIVITY_SOURCE_MODIFIED"
    );
    assert_eq!(recorder.events.last().unwrap()["gap"], "truncated-source");
    assert_eq!(fs::read_to_string(&cursor_path).unwrap(), before);
    fs::write(path, "").unwrap();
    assert_eq!(
        run(&mut recorder, &interval, &attr).unwrap_err().code(),
        "ACTIVITY_SOURCE_REPLACED"
    );
}

#[test]
fn rendered_deferred_ambiguous_claim_and_cancelled_receipt() {
    let mut f = Fixture::new(CODEX);
    f.step(0);
    let first = f.read().unwrap();
    let mut recorder = Recorder::default();
    let claim = json!({"id":INSTRUCTION,"status":"rendered","expectedTurn":1,"targetSessionId":f.session["id"]});
    let mut history = History {
        instructions: vec![claim.clone()],
        ..Default::default()
    };
    let dir = f.tmp.path().join("cursors");
    TurnNativeCapture::new(&dir, &mut recorder, &mut history).capture_running(
        &f.session,
        &first["pending"],
        1,
    );
    assert!(recorder.events.is_empty());
    history.instructions.push(claim.clone());
    TurnNativeCapture::new(&dir, &mut recorder, &mut history).capture_running(
        &f.session,
        &first["pending"],
        1,
    );
    assert_eq!(recorder.events[0]["gap"], "attribution-conflict");
    history.events.push(json!({"cursor":2,"kind":"turn","data":{"turnNumber":1,"semanticTurnId":"codex:one",
        "outcome":"cancelled","transport":"provider-native","providerOccurredAt":"2026-12-16T00:00:10.000Z",
        "nativeActivity":first["pending"]}}));
    let mut cancelled = claim.clone();
    cancelled["status"] = "cancelled".into();
    TurnNativeCapture::new(&dir, &mut recorder, &mut history)
        .capture_instruction(&cancelled, Some(&f.session));
    assert!(
        recorder
            .events
            .iter()
            .any(|e| e["outcome"] == "cancelled" && e["instructionId"] == INSTRUCTION)
    );
    assert_eq!(recorder.events.last().unwrap()["gap"], "missing-result");
    history.events.push(history.events[0].clone());
    TurnNativeCapture::new(&dir, &mut recorder, &mut history)
        .capture_instruction(&cancelled, Some(&f.session));
    assert_eq!(recorder.events.last().unwrap()["gap"], "unsupported-source");
}

#[test]
fn unchanged_running_tail_does_not_repeat_marker_and_origin_follows_prompt_window() {
    let mut f = Fixture::new(CODEX);
    f.step(0);
    let tail = f.read().unwrap()["pending"].clone();
    let mut recorder = Recorder::default();
    let mut history = History {
        events: vec![
            json!({"cursor":1,"kind":"prompt","source":"human","data":{"initial":true}}),
            json!({"cursor":2,"kind":"turn","data":{"turnNumber":1}}),
            json!({"cursor":3,"kind":"prompt","source":"human","id":INSTRUCTION}),
        ],
        ..History::default()
    };
    let mut capture =
        TurnNativeCapture::new(f.tmp.path().join("cursors"), &mut recorder, &mut history);
    capture.capture_running(&f.session, &tail, 2);
    capture.capture_running(&f.session, &tail, 2);
    assert_eq!(recorder.events.len(), 2);
    assert_eq!(recorder.events[0]["origin"], "direct-input");
    assert_eq!(recorder.events[0]["causationId"], INSTRUCTION);
}

#[test]
fn large_answer_spills_and_only_unseen_bodies_are_materialized() {
    let mut f = Fixture::new(CODEX);
    f.step(0);
    let answer = "a".repeat(513 * 1024);
    let turn = json!({"type":"event_msg","timestamp":"2026-12-16T00:01:00Z",
        "payload":{"type":"task_complete","turn_id":"large","last_agent_message":answer}});
    f.append(bytes(&turn) + "\n");
    let projection = f.source.refresh(&f.session, None).unwrap();
    let out = projection.prepare(&Value::Null, 1).unwrap();
    assert_eq!(out.observation["turns"][0]["text"], answer);
    let ledger = json!({"turns":[{"data":{"provider":"codex","nativeSessionId":projection.source.native_session_id,
        "transport":"provider-native","semanticTurnId":"codex:large"}}]});
    let next = projection.prepare(&ledger, 2).unwrap();
    assert!(list(&next.observation["turns"]).is_empty());
    assert!(next.running.is_none());
}

#[test]
fn trusted_host_reads_share_existing_turn_and_telemetry_projection() {
    use crate::store::{BoundSource, ThreadTranscriptStore};
    let f = Fixture::new(CLAUDE);
    let id = text(&f.session["id"]);
    let mut reader = BoundObservation::new(BoundSource {
        path: f.path.clone(),
        session_id: id.into(),
        provider: "claude".into(),
        native_session_id: id.into(),
        cwd: "/workspace".into(),
    });
    let mut store = ThreadTranscriptStore::new(f.tmp.path());
    f.step(0);
    let running = reader.refresh(&mut store, 1, "now").unwrap();
    assert_eq!(running["nativeActivity"], "working");
    assert_eq!(running["turns"], json!([]));
    assert_eq!(
        reader.reader.read_observed_model().unwrap()["model"],
        "claude-opus"
    );
    f.step(1);
    let settled = reader.refresh(&mut store, 1, "now").unwrap();
    assert_eq!(settled["turns"][0]["providerTurnId"], "after-hook");
    assert_eq!(settled["nativeActivity"], "idle");
    assert_eq!(settled["nativeFallbackAllowed"], false);
    assert_eq!(
        settled["activityVersion"],
        format!(
            "{}:{}:after-hook",
            f.path.display(),
            f.path.metadata().unwrap().len()
        )
    );
}

#[test]
fn growing_transcript_revalidates_interior_identity_before_continuity() {
    use std::os::unix::fs::FileExt;
    let mut f = Fixture::new(CLAUDE);
    let pad = bytes(&json!({"pad":"x".repeat(400)})) + "\n";
    let identity = bytes(&json!({"sessionId":f.session["id"]})) + "\n";
    f.append(&pad);
    f.append(&identity);
    f.append(&pad);
    let mut calls = Vec::new();
    let mut sink = |_: &str, _: &str, message: Value| {
        calls.push(message);
        Ok(())
    };
    f.source.refresh(&f.session, Some(&mut sink)).unwrap();
    let offset = pad.len() + identity.find(text(&f.session["id"])).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&f.path)
        .unwrap()
        .write_all_at(INSTRUCTION.as_bytes(), offset as u64)
        .unwrap();
    f.step(0);
    let warm = f.source.refresh(&f.session, Some(&mut sink)).err();
    let mut cold = ContainerNativeSource::new(f.tmp.path().join("containers"));
    let err = cold.refresh(&f.session, Some(&mut sink)).err().unwrap();
    assert_eq!(err.code(), "NATIVE_BINDING_CONFLICT");
    assert_eq!(warm.as_ref().map(StoreError::code), Some(err.code()));
    assert!(calls.is_empty(), "rejected tail reached continuity");
}
