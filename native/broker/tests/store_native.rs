use cyberdeck_broker::store::{
    BoundSource, NativeTranscriptReader, Result, ThreadTranscriptStore, files,
};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;

const AT: &str = "2026-12-15T00:00:00.000Z";
const SESSION: &str = "10000000-0000-4000-8000-000000000001";
fn reader(path: &Path, provider: &str) -> NativeTranscriptReader {
    NativeTranscriptReader::new(BoundSource {
        path: path.into(),
        provider: provider.into(),
        session_id: SESSION.into(),
        native_session_id: "native".into(),
        cwd: "/work".into(),
    })
}

fn meta() -> Value {
    json!({"type":"session_meta","payload":{"id":"native","originator":"codex-tui","timestamp":AT,"cwd":"/work"}})
}
fn complete(id: &str) -> Value {
    json!({"type":"event_msg","timestamp":AT,"payload":{"type":"task_complete","turn_id":id,"last_agent_message":id}})
}

#[test]
fn controlled_adoption_has_native_start_and_matching_completion_evidence() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("codex.jsonl");
    let mut out = files::open_private_append_file(&file)?;
    let mut reader = reader(&file, "codex");
    writeln!(out, "{}", meta())?;
    let start = json!({"type":"event_msg","timestamp":AT,"payload":{"type":"task_started","turn_id":"foreground"}});
    for (event, kind, activity) in [
        (start, "task_started", "working"),
        (complete("foreground"), "task_complete", "idle"),
    ] {
        writeln!(out, "{event}")?;
        reader.refresh(&Value::Null, AT)?;
        let obs = reader.observe_provider_turns()?;
        let a = &obs["evidence"];
        assert_eq!(obs["activity"], activity, "{obs}");
        assert_eq!(a["kind"], kind, "{obs}");
        assert_eq!(a["providerTurnId"], "foreground", "{obs}");
        assert_eq!(a["occurredAt"], AT, "{obs}");
        assert_eq!(a["nativeSessionId"], "native", "{obs}");
        if kind == "task_complete" {
            let t = &obs["turns"][0];
            assert_eq!(t["providerTurnId"], "foreground", "{obs}");
            assert_eq!(t["data"]["nativeSessionId"], "native", "{obs}");
            assert_eq!(t["providerOccurredAt"], AT, "{obs}");
            assert_eq!(t["data"]["nativeTimestampKnown"], true);
        }
    }
    let following = json!({"type":"event_msg","timestamp":AT,"payload":{"type":"task_started","turn_id":"followup"}});
    writeln!(out, "{following}")?;
    reader.refresh(&Value::Null, AT)?;
    let later = reader.observe_provider_turns()?;
    assert_eq!(later["evidence"]["kind"], "task_started");
    assert_eq!(ids(&reader)?, json!(["foreground"]));
    writeln!(
        out,
        "{}",
        json!({"type":"event_msg","timestamp":AT,"payload":{"type":"turn_aborted","turn_id":"followup","reason":"interrupted"}})
    )?;
    reader.refresh(&Value::Null, AT)?;
    let aborted = reader.observe_provider_turns()?;
    assert_eq!(aborted["turns"][1]["data"]["outcome"], "cancelled");
    assert_eq!(aborted["evidence"]["kind"], "turn_aborted");
    Ok(())
}
fn ledger(id: &str) -> Value {
    json!({"lastNativeTurn":{"data":{"transport":"provider-native","semanticTurnId":format!("codex:{id}")}}})
}
fn ids(reader: &NativeTranscriptReader) -> Result<Value> {
    Ok(Value::Array(
        reader.observe_provider_turns()?["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["providerTurnId"].clone())
            .collect(),
    ))
}

#[test]
fn exact_codex_receipt_boundary_beats_timestamp_ties_and_replays() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("codex.jsonl");
    let mut out = files::open_private_append_file(&file)?;
    writeln!(out, "{}", meta())?;
    for id in ["before", "closed", "after", "before", "after"] {
        writeln!(out, "{}", complete(id))?;
    }
    let mut reader = reader(&file, "codex");
    reader.refresh(&Value::Null, AT)?;
    assert_eq!(ids(&reader)?, json!(["before", "closed", "after"]));
    reader.refresh(&ledger("closed"), AT)?;
    assert_eq!(ids(&reader)?, json!(["after"]));
    reader.refresh(&ledger("missing"), AT)?;
    assert_eq!(ids(&reader)?, json!([]));
    writeln!(out, "{}\n{}", complete("missing"), complete("last"))?;
    reader.refresh(&ledger("missing"), AT)?;
    assert_eq!(ids(&reader)?, json!(["last"]));
    Ok(())
}

#[test]
fn native_scan_respects_older_semantic_history_beyond_ledger() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = ThreadTranscriptStore::new(dir.path());
    let file = dir.path().join("codex.jsonl");
    let mut out =
        files::open_private_append_file(&dir.path().join("threads/semantic-transcript.jsonl"))?;
    for n in 1..=66 {
        let row = json!({"id":SESSION,"sessionId":SESSION,"cursor":n,"occurredAt":AT,"kind":"turn",
             "source":"provider","data":{"turnNumber":n,"semanticTurnId":format!("codex:{n}"),"transport":"terminal-replay-fallback"}});
        writeln!(out, "{row}")?;
    }
    fs::write(
        &file,
        format!("{}\n{}\n{}\n", meta(), complete("1"), complete("new")),
    )?;
    let mut reader = reader(&file, "codex");
    let ledger = store.read_completion_ledger(SESSION)?;
    assert_eq!(ledger["turns"][0]["data"]["turnNumber"], 3);
    store.refresh_native(&mut reader, AT)?;
    assert_eq!(ids(&reader)?, json!(["new"]));
    Ok(())
}

#[test]
fn corrupt_or_foreign_frames_invalidate_projection_until_revalidated() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("codex.jsonl");
    let mut reader = reader(&file, "codex");
    let valid = format!("{}\n{}\n", meta(), complete("ok"));
    for (bad, code) in [
        ("{".to_owned(), "NATIVE_FRAME_INVALID"),
        (complete("").to_string(), "NATIVE_FINAL_INVALID"),
        (
            meta().to_string().replace("/work", "/foreign"),
            "NATIVE_BINDING_CONFLICT",
        ),
    ] {
        fs::write(&file, &valid)?;
        reader.refresh(&Value::Null, AT)?;
        assert_eq!(ids(&reader)?, json!(["ok"]));
        let mut out = files::open_private_append_file(&file)?;
        writeln!(out, "{}\n{bad}", complete("partial"))?;
        assert_eq!(reader.refresh(&Value::Null, AT).unwrap_err().code(), code);
        assert!(reader.read_transcript_messages().is_empty());
        assert_eq!(ids(&reader)?, json!([]));
        assert_eq!(reader.offset(), 0);
    }
    Ok(())
}

#[test]
fn only_a_committed_claude_clear_retires_the_native_source() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("claude.jsonl");
    let mut reader = reader(&file, "claude");
    let clear = json!({"type":"user","message":{"role":"user","content":"<command-name>/clear</command-name>"}});
    let mut tool = clear.clone();
    tool["toolUseResult"] = true.into();
    let mut out = files::open_private_append_file(&file)?;
    write!(out, "{tool}\n{clear}")?;
    reader.refresh(&Value::Null, AT)?;
    assert_eq!(reader.offset(), tool.to_string().len() as u64 + 1);
    writeln!(out)?;
    assert_eq!(
        reader.refresh(&Value::Null, AT).unwrap_err().code(),
        "NATIVE_CONVERSATION_CLEARED"
    );
    assert_eq!(reader.offset(), 0);
    assert_eq!(ids(&reader)?, json!([]));
    Ok(())
}

#[test]
fn claude_clear_replay_requires_an_exact_opening_and_is_single_use() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("claude.jsonl");
    let header = json!({"type":"derived-from","sessionId":"native",
        "sessions":[{"type":"claude_code_session","via":"clear","id":SESSION}]});
    let caveat = json!({"type":"user","isMeta":true,"rowSource":"harness","parentUuid":null,
        "uuid":"notice","sessionId":"native","cwd":"/work",
        "message":{"content":"<local-command-caveat>local command"}});
    let clear = json!({"type":"user","message":{"role":"user","content":"<command-name>/clear</command-name>"},
        "rowSource":"local","parentUuid":"notice","cwd":"/work","sessionId":"native"});
    for prefix in [
        format!("{caveat}"),
        format!("{}\n{caveat}", header.to_string().replace(SESSION, OTHER)),
        format!(
            "{header}\n{}",
            caveat.to_string().replace("notice", "foreign")
        ),
        format!("{header}\n{{\"type\":\"assistant\"}}\n{caveat}"),
        format!("{header}\n{caveat}\n{clear}"),
    ] {
        fs::write(&file, format!("{prefix}\n{clear}\n"))?;
        assert_eq!(
            reader(&file, "claude")
                .refresh_observations(AT)
                .unwrap_err()
                .code(),
            "NATIVE_CONVERSATION_CLEARED"
        );
    }
    fs::write(&file, format!("{header}\n{caveat}\n"))?;
    let mut r = reader(&file, "claude");
    r.refresh(&Value::Null, AT)?;
    let mut out = files::open_private_append_file(&file)?;
    writeln!(out, "{clear}")?;
    r.refresh(&Value::Null, AT)?;
    assert_eq!(r.offset(), file.metadata()?.len());
    writeln!(out, "{clear}")?;
    assert_eq!(
        r.refresh(&Value::Null, AT).unwrap_err().code(),
        "NATIVE_CONVERSATION_CLEARED"
    );
    assert_eq!(r.offset(), 0);
    Ok(())
}

const OTHER: &str = "10000000-0000-4000-8000-000000000002";

fn input(provider: &str) -> Value {
    json!({"sessionId":SESSION,"createdAt":AT,"cwd":"/work","provider":provider,"codexMarkerRequired":true})
}

#[test]
fn copied_bindings_reject_other_claimants_invalid_mappings_and_symlinks() -> Result<()> {
    use cyberdeck_broker::store::NativeSources;
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let copy = root.join("providers");
    fs::create_dir(&copy)?;
    fs::write(copy.join("conversation.jsonl"), format!("{}\n", meta()))?;
    symlink(copy.join("conversation.jsonl"), copy.join("link"))?;
    let sources = NativeSources::new(root, Path::new("/recorded"), &copy)?;
    for provider in ["codex", "claude"] {
        let directory = root.join(format!("threads/{provider}-conversations"));
        fs::create_dir_all(&directory)?;
        let file = |id| directory.join(format!("{id}.json"));
        let mut row = json!({"sessionId":SESSION, "nativeSessionId":"native", "cwd":"/work",
            "transcriptPath":"/recorded/conversation.jsonl"});
        if provider == "claude" {
            row["source"] = "resume".into();
            row["observedAt"] = AT.into();
        }
        let mut input = input(provider);
        input["codexMarkerRequired"] = false.into();
        let code = || sources.resolve(&input, None).unwrap_err().code();
        fs::write(file(SESSION), row.to_string())?;
        assert_eq!(
            sources.resolve(&input, None)?.path,
            copy.join("conversation.jsonl")
        );
        let mut other = row.clone();
        other["sessionId"] = OTHER.into();
        fs::write(file(OTHER), other.to_string())?;
        assert_eq!(code(), "NATIVE_BINDING_MULTIPLE_CLAIMANTS");
        fs::remove_file(file(OTHER))?;
        for path in ["/recorded/../outside", "/wrong/path", "/recorded/link"] {
            row["transcriptPath"] = path.into();
            fs::write(file(SESSION), row.to_string())?;
            assert_eq!(code(), "NATIVE_BINDING_CONFLICT");
        }
        fs::write(file(SESSION), "{bad")?;
        assert_eq!(code(), "NATIVE_BINDING_INVALID");
    }
    Ok(())
}

#[test]
fn copied_discovery_requires_unique_launch_evidence_and_never_rebinds() -> Result<()> {
    use cyberdeck_broker::store::NativeSources;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let copy = root.join("providers");
    let day = copy.join("2026/12/14");
    fs::create_dir_all(&day)?;
    let sources = NativeSources::new(root, Path::new("/recorded"), &copy)?;
    let input = input("codex");
    let launch = json!({"id":"task-id","text":"launch"});
    let resolve = || sources.resolve(&input, Some(&launch));
    assert_eq!(resolve().unwrap_err().code(), "NATIVE_SOURCE_MISSING");
    let path = day.join("test.jsonl");
    let context = |id| json!({"type":"turn_context","payload":{"developer_instructions":format!("[cyberdeck-native-session:{id}]")}});
    let message = json!({"type":"event_msg","payload":{"type":"user_message","message":"launch"}});
    let history = |id| format!("{}\n{}\n{message}\n", meta(), context(id));
    fs::write(&path, history(OTHER))?;
    assert_eq!(resolve().unwrap_err().code(), "NATIVE_SOURCE_MISSING");
    let echo = json!({"type":"response_item","payload":{"type":"message","role":"assistant",
        "content":[{"type":"input_text","text":context(SESSION)["payload"]["developer_instructions"]}]}});
    fs::write(&path, format!("{}\n{message}\n{echo}\n", meta()))?;
    assert_eq!(resolve().unwrap_err().code(), "NATIVE_CONVERSATION_UNBOUND");
    let mut legacy = input.clone();
    legacy["codexMarkerRequired"] = false.into();
    assert_eq!(sources.resolve(&legacy, Some(&launch))?.path, path);
    legacy["createdAt"] = "2026-12-15T00:00:31Z".into();
    assert_eq!(
        sources.resolve(&legacy, Some(&launch)).unwrap_err().code(),
        "NATIVE_CONVERSATION_UNBOUND"
    );
    fs::write(&path, history(SESSION))?;
    assert_eq!(resolve()?.path, path);
    fs::write(day.join("other.jsonl"), history(SESSION))?;
    assert_eq!(resolve().unwrap_err().code(), "NATIVE_BINDING_AMBIGUOUS");
    assert!(!root.join("threads").try_exists()?);
    Ok(())
}

#[test]
fn malformed_complete_frames_keep_independent_model_and_usage_observations() -> Result<()> {
    let ts = cyberdeck_broker::jsjson::parse(include_str!("fixtures/store/ts/expected.json"))?;
    let dir = tempfile::tempdir()?;
    for provider in ["codex", "claude"] {
        let path = dir.path().join(provider);
        let sample = &ts["native"][provider];
        let damaged = &ts[format!("{provider}Damaged")];
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("tests/fixtures/store/ts/samples/{provider}.jsonl")),
            &path,
        )?;
        let mut r = NativeTranscriptReader::new(BoundSource {
            path: path.clone(),
            provider: provider.into(),
            session_id: sample["sessionId"].as_str().unwrap().into(),
            native_session_id: sample["nativeSessionId"].as_str().unwrap().into(),
            cwd: "/work".into(),
        });
        r.refresh_observations(AT)?;
        assert_eq!(r.read_observed_model().as_ref(), Some(&sample["model"]));
        let mut out = files::open_private_append_file(&path)?;
        out.write_all(damaged["suffix"].as_str().unwrap().as_bytes())?;
        for _ in 0..2 {
            assert_eq!(
                r.refresh(&Value::Null, AT).unwrap_err().code(),
                "NATIVE_FRAME_INVALID"
            );
            assert!(r.read_transcript_messages().is_empty());
            assert!(ids(&r)?.as_array().unwrap().is_empty());
            assert_eq!(r.read_observed_model().as_ref(), Some(&damaged["model"]));
            assert_eq!(r.read_provider_budget_telemetry(true), damaged["weekly"]);
        }
        if provider == "codex" {
            writeln!(out, "\n{}", meta())?;
            assert_eq!(
                r.refresh_observations(AT).unwrap_err().code(),
                "NATIVE_BINDING_CONFLICT"
            );
            assert!(r.read_observed_model().is_none());
            assert_eq!(r.read_provider_budget_telemetry(true), json!({}));
        }
    }
    Ok(())
}

#[test]
fn bad_line_after_only_claude_model_does_not_erase_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("claude.jsonl");
    fs::write(
        &file,
        "{\"type\":\"assistant\",\"message\":{\"model\":\"example\"}}\nbad\n",
    )?;
    let mut r = reader(&file, "claude");
    assert_eq!(
        r.refresh(&Value::Null, AT).unwrap_err().code(),
        "NATIVE_FRAME_INVALID"
    );
    assert_eq!(r.read_observed_model(), Some(json!({"model":"example"})));
    Ok(())
}
