//! Direct handler tests on private copies of R2's TS store and synthetic journals.
use cyberdeck_broker::{
    jsjson,
    methods::sessions::{Model, handle},
    projection::{context::ReadContext, sessions::Sessions},
};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tempfile::{TempDir, tempdir};

const ONE: &str = "00000000-0000-4000-8000-000000000001";
const TWO: &str = "00000000-0000-4000-8000-000000000002";
const THREE: &str = "00000000-0000-4000-8000-000000000003";
const FOUR: &str = "00000000-0000-4000-8000-000000000004";
const AT: &str = "2026-12-15T00:00:00.000Z";

fn open(dir: &TempDir) -> Arc<Sessions> {
    Arc::new(
        Sessions::open(Arc::new(ReadContext {
            state_dir: dir.path().to_owned(),
        }))
        .unwrap(),
    )
}
fn call(model: &Model, name: &str, params: Value) -> Value {
    handle(model, name, &params).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}
fn copy(dir: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(dir).unwrap() {
        let src = entry.unwrap().path();
        let dst = to.join(src.file_name().unwrap());
        if src.is_dir() {
            copy(&src, &dst)
        } else {
            fs::copy(src, dst).unwrap();
        }
    }
}
fn write(dir: &TempDir, path: &str, data: impl AsRef<[u8]>) {
    let path = dir.path().join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

fn fixture() -> (TempDir, Value) {
    let dir = tempdir().unwrap();
    copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/store/ts")
            .as_path(),
        dir.path(),
    );
    write(
        &dir,
        "config.json",
        r#"{"threadRetention":{"maxAgeDays":null}}"#,
    );
    let expected =
        jsjson::parse_slice(&fs::read(dir.path().join("expected.json")).unwrap()).unwrap();
    (dir, expected)
}

#[test]
fn catalog_order_recovery_receipts_and_no_pty_replay() {
    let (dir, expected) = fixture();
    let sessions = open(&dir);
    let model = Model::new(sessions.clone());
    let list = call(&model, "session.list", Value::Null);
    assert_eq!(list, call(&model, "thread.list", json!({"ignored":true})));
    assert_eq!(list[0], expected["sessions"][0]);
    assert_eq!(list[1]["id"], ONE);
    assert_eq!(list[1]["executionState"], "cancelled");
    assert_eq!(list[1]["attentionState"], "interrupted");
    assert_eq!(list[1]["exitCode"], -1);
    assert_eq!(sessions.active_workers(), 0);
    assert_eq!(
        call(&model, "session.snapshot", json!({"sessionId":ONE})),
        json!({"data":""})
    );
    assert_eq!(
        call(
            &model,
            "session.launchRecord",
            json!({"sessionId":ONE,"extra":1})
        )["launchRecord"],
        expected["sessions"][1]["launchRecord"]
    );
    assert_eq!(
        call(&model, "session.launchRecord", json!({"sessionId":TWO}))["launchRecord"],
        Value::Null
    );
    assert_eq!(
        call(
            &model,
            "thread.read",
            json!({"sessionId":ONE,"afterCursor":1,"limit":3})
        ),
        expected["threads"]["page"]
    );
    assert_eq!(
        call(&model, "thread.changes", json!({})),
        expected["threads"]["all"]
    );
    for name in ["session.snapshot", "session.launchRecord", "thread.read"] {
        assert_eq!(
            handle(&model, name, &json!({"sessionId":FOUR}))
                .unwrap_err()
                .code,
            "SESSION_NOT_FOUND"
        );
    }
    let fleet = call(&model, "fleet.snapshot", json!({}));
    let row = &fleet["snapshot"]["threads"][1];
    assert!(row["record"].get("launchRecord").is_none());
    assert!(row["record"].get("providerInstructions").is_none());
    assert_eq!(row["workerTruth"]["completedTurns"], 3);
    assert_eq!(row["workerTruth"]["canonicalTurns"], 1);
    assert_eq!(row["workerTruth"]["pendingInstructions"], 0);
    assert_eq!(row["workerTruth"]["state"], "interrupted");
    assert_eq!(row["runtimePresence"], "absent");
    let workers = call(
        &model,
        "local.worker.v1.snapshot",
        json!({"schemaVersion":1}),
    );
    assert_eq!(
        workers["workers"][1]["parent"],
        json!({"sessionId":THREE,"kind":"unknown"})
    );
    assert_eq!(workers["workers"][1]["taskSummary"], "Untitled worker");
}

#[test]
fn fleet_identity_privacy_preferences_and_read_only_detach() {
    let (dir, e) = fixture();
    let model = Model::new(open(&dir));
    for (name, key) in [
        ("fleet.preferences", "profiles"),
        ("fleet.folderDispositions", "folders"),
        ("fleet.visit", "visit"),
        ("fleet.nvimLayout", "enabled"),
    ] {
        assert_eq!(call(&model, name, json!({})), e["fleet"][key]);
    }
    assert_eq!(
        call(&model, "fleet.projects", Value::Null),
        e["projectOrder"]
    );
    let owners = call(&model, "fleet.orchestratorOwnership", Value::Null);
    assert_eq!(owners[0]["controllerId"], "orchestrator:fleet");
    assert_eq!(
        owners[1]["controllerId"],
        format!("orchestrator:fleet:peer:{TWO}")
    );
    assert_eq!(owners[2]["controllerId"], "orchestrator:resident:strigoi");
    let views = call(&model, "fleet.workerCoordination", Value::Null);
    assert_eq!(views[0]["subjectId"], ONE);
    assert_eq!(views[0]["currentController"]["scope"], "fleet:fleet");
    assert_eq!(views[1]["sessionId"], TWO);
    assert_eq!(views[1]["leaseHealth"], "orphaned");
    assert_eq!(views[1]["adoptable"], false);
    assert!(!jsjson::stringify(&views).unwrap().contains("token"));
    assert!(!jsjson::stringify(&views).unwrap().contains("leaseId"));
    assert!(
        !dir.path()
            .join("orchestration/worker-coordination-v1.jsonl.lock.sqlite")
            .exists()
    );
    let log = dir.path().join("ui/fleet-detaches.jsonl");
    let before = fs::read(&log).unwrap();
    let stale = handle(
        &model,
        "fleet.reattach",
        &json!({"detachIdentity":" operator "}),
    )
    .unwrap_err();
    assert_eq!(stale.code, "METHOD_NOT_FOUND");
    assert_eq!(fs::read(log).unwrap(), before);
}

#[test]
fn connection_retains_exact_base_until_unsubscribe_and_sends_project_delta() {
    let (dir, _) = fixture();
    let sessions = open(&dir);
    let a = Model::new(sessions.clone());
    let b = Model::new(sessions);
    let full = call(&a, "fleet.snapshot", json!({"includeTiming":true}));
    let base = json!({"version":full["version"]});
    assert!(full["timing"]["projectionMs"].is_number());
    assert_eq!(
        call(&a, "fleet.snapshot", base.clone())["kind"],
        "unchanged"
    );
    assert_eq!(call(&b, "fleet.snapshot", base.clone())["kind"], "full");
    let prefs = dir.path().join("ui/fleet-preferences.jsonl");
    let mut contents = fs::read(&prefs).unwrap();
    contents.truncate(contents.iter().rposition(|b| *b == b'\n').unwrap() + 1);
    let project = json!({"recordType":"fleet.project","root":"/example","registered":true,"persistedAt":AT,"eventId":FOUR});
    contents.extend_from_slice(format!("{}\n", jsjson::stringify(&project).unwrap()).as_bytes());
    fs::write(prefs, contents).unwrap();
    let delta = call(&a, "fleet.snapshot", base.clone());
    assert_eq!(delta["kind"], "delta");
    assert_eq!(
        delta["projects"],
        json!([
            "/a", "/A", "/ä", "/abc_", "/abc-", "/é", "/É", "/example", "/work", "/z"
        ])
    );
    assert_eq!(delta["upsert"], json!([]));
    let mut second = call(&b, "fleet.snapshot", base);
    for reply in [&delta, &second] {
        assert!(reply["validateInMs"].as_u64().is_some_and(|ms| ms <= 2_000));
    }
    // The validation deadline is independent of the retained revision.
    second["validateInMs"] = delta["validateInMs"].clone();
    assert_eq!(second, delta);
    call(&a, "fleet.unsubscribe", json!({}));
    let current = json!({"version":delta["version"]});
    assert_eq!(call(&a, "fleet.snapshot", current.clone())["kind"], "full");
    assert_eq!(call(&b, "fleet.snapshot", current)["kind"], "unchanged");
}

#[test]
fn activity_combines_retained_segments_audits_reports_handoffs_and_legacy_migration() {
    let (dir, e) = fixture();
    let model = Model::new(open(&dir));
    let stored = call(&model, "activity.read", json!({"runId":FOUR}));
    assert_eq!(stored["events"], e["activity"]["run"]);
    assert_eq!(
        call(
            &model,
            "activity.readSession",
            json!({"sessionId":ONE,"afterSequence":4,"limit":5})
        )["events"],
        e["activity"]["session"]
    );
    let page = call(
        &model,
        "activity.readSession",
        json!({"sessionId":ONE,"afterSequence":21}),
    );
    let events = page["events"].as_array().unwrap();
    assert_eq!(events.len(), 9);
    assert_eq!(
        events[0]["coordination"]["auditId"],
        e["coordination"]["audits"][0]["auditId"]
    );
    assert_eq!(events[1]["kind"], "worker.report");
    assert_eq!(events[6]["parentEventId"], events[5]["eventId"]);
    assert_eq!(events[7]["coordination"]["state"], "pending");
    assert_eq!(events[8]["coordination"]["state"], "consumed");
    assert_eq!(events[8]["parentEventId"], events[7]["eventId"]);
    assert_eq!(call(&model, "activity.health", json!({})), stored["health"]);
    assert_eq!(stored["health"]["retained"], 30);
    assert_eq!(stored["health"]["dropped"], 2);
    assert_eq!(stored["health"]["pinned"], 1);
    assert_eq!(
        call(&model, "activity.read", json!({"runId":TWO}))["events"][0]["coordination"]["operation"],
        "register"
    );
}

fn record(id: &str, state: &str) -> Value {
    json!({"provider":"claude","cwd":"/work","id":id,"detached":true,"sandbox":"read-only",
        "createdAt":AT,"updatedAt":AT,"executionState":state,"attachmentState":"watched","pid":10,
        "exitCode":0,"childIds":[],"pinned":true})
}

fn catalog(dir: &TempDir, records: &[Value]) {
    let mut body = String::new();
    for r in records {
        let row =
            json!({"recordType":"session.snapshot","eventId":r["id"],"persistedAt":AT,"record":r});
        body.push_str(&format!("{}\n", jsjson::stringify(&row).unwrap()));
    }
    write(dir, "sessions/catalog.jsonl", body);
}

#[test]
fn retention_rescues_ancestors_and_provider_limits_outrank_failed_exit() {
    let dir = tempdir().unwrap();
    write(
        &dir,
        "config.json",
        r#"{"threadRetention":{"maxThreads":1,"maxAgeDays":null}}"#,
    );
    let mut records: Vec<_> = [ONE, TWO, THREE, FOUR]
        .iter()
        .map(|id| record(id, "exited"))
        .collect();
    for r in &mut records {
        r["pinned"] = false.into()
    }
    records[1]["childIds"] = json!([THREE]);
    records[2]["childIds"] = json!([ONE]);
    records[0]["termination"] =
        json!({"kind":"session-limit","reason":"Wait for reset","detail":"cap","at":AT});
    records[0]["executionState"] = "failed".into();
    catalog(&dir, &records);
    let model = Model::new(open(&dir));
    let list = call(&model, "session.list", json!({}));
    assert_eq!(list.as_array().unwrap().len(), 3);
    assert_eq!(list[2]["id"], THREE);
    assert_eq!(list[0]["attentionState"], "failed");
    assert_eq!(list[0]["attachmentState"], "detached");
    let first = call(&model, "fleet.snapshot", json!({}))["snapshot"]["threads"][0].clone();
    assert_eq!(first["workerTruth"]["state"], "provider-limit");
    assert_eq!(first["workerTruth"]["detail"], "Wait for reset");
    assert!(first["workerTruth"]["providerLimit"].get("at").is_none());
}

#[test]
fn strict_zod_issues_follow_schema_order_and_unknown_keys_preserve_input_order() {
    let dir = tempdir().unwrap();
    let model = Model::new(open(&dir));
    let error = handle(
        &model,
        "activity.readSession",
        &json!({"b":1,"a":2,"afterSequence":-2,"limit":1.5}),
    )
    .unwrap_err();
    assert_eq!(error.code, "INVALID_REQUEST");
    let issues: Value = jsjson::parse(&error.message).unwrap();
    assert_eq!(issues[0]["path"], json!(["afterSequence"]));
    assert_eq!(issues[1]["format"], "safeint");
    assert_eq!(
        issues[2]["message"],
        "Invalid input: expected string, received undefined"
    );
    assert_eq!(issues[3]["message"], "Unrecognized keys: \"b\", \"a\"");
    for method in [
        "local.worker.v1.subscribe",
        "local.worker.v1.unsubscribe",
        "local.worker.v1.snapshot",
    ] {
        assert_eq!(
            handle(&model, method, &json!({"schemaVersion":2}))
                .unwrap_err()
                .code,
            "INVALID_REQUEST"
        );
    }
    assert!(handle(&model, "thread.changes", &json!({"limit":2001})).is_err());
    assert!(handle(&model, "fleet.snapshot", &json!({"includeTiming":0})).is_err());
    assert!(handle(&model, "session.stop", &json!({"sessionId":ONE})).is_err());
}

#[test]
fn telemetry_and_execution_use_only_local_records_and_ignore_crash_tail() {
    let dir = tempdir().unwrap();
    write(
        &dir,
        "config.json",
        r#"{"sentry":{"enabled":true,"dsn":"https://abc123@example.invalid/7","dailyEnvelopeCap":32}}"#,
    );
    write(
        &dir,
        "activity/telemetry-budget.json",
        "{\"day\":\"2026-12-15\",\"used\":1,\"seen\":[\"a\"]}\n\"b\"\nnull\n",
    );
    let mut execution = json!({"schemaVersion":1,"phase":"reserved","updatedAt":AT,
        "ref":{"sessionId":ONE,"workerId":ONE,"executionId":TWO,"brokerId":THREE,"executor":"orbstack-container","generation":1,"workspaceId":"tmp"},
        "request":{"executor":"orbstack-container","profile":"ordinary"}});
    let prior = execution.clone();
    execution["phase"] = "failed".into();
    execution["failure"] = "timeout".into();
    write(&dir, "execution-broker-id", THREE);
    let journal = format!(
        "{}\n{}\n{{",
        jsjson::stringify(&prior).unwrap(),
        jsjson::stringify(&execution).unwrap()
    );
    write(&dir, "worker-executions.jsonl", &journal);
    let model = Model::new(open(&dir));
    assert_eq!(
        call(&model, "telemetry.health", Value::Null)["budget"],
        json!({"day":"2026-12-15","used":3,"cap":32,"dropped":0})
    );
    let health = call(&model, "execution.health", Value::Null);
    assert_eq!(health["records"], json!([execution]));
    assert_eq!(
        health["retainedFailures"][0],
        json!({"sessionId":ONE,"failure":"timeout","cleanupFailed":false,"registered":false})
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("worker-executions.jsonl")).unwrap(),
        journal
    );
}

#[test]
fn telemetry_refuses_unusable_sink_and_truncated_budget_without_exporting() {
    let dir = tempdir().unwrap();
    let degraded =
        json!({"enabled":false,"degraded":true,"code":"TELEMETRY_INITIALIZATION_FAILED"});
    for url in [
        "https://example.invalid",
        "http://abcdef@example.invalid/7",
        "https://abc:private@example.invalid/7",
        "https://abc@example.invalid/fleet",
    ] {
        let config = json!({"sentry":{"enabled":true,"dsn":url,"dailyEnvelopeCap":32}});
        write(&dir, "config.json", jsjson::stringify(&config).unwrap());
        assert_eq!(open(&dir).telemetry_health().unwrap(), degraded);
    }
    write(
        &dir,
        "config.json",
        r#"{"sentry":{"enabled":true,"dsn":"https://abc@example.invalid/7","dailyEnvelopeCap":32}}"#,
    );
    write(
        &dir,
        "activity/telemetry-budget.json",
        "{\"day\":\"2026-12-15\",\"used\":0,\"seen\":[]}\n\"truncated\"",
    );
    assert_eq!(open(&dir).telemetry_health().unwrap(), degraded);
}

#[test]
fn scout_terminal_recovery_uses_the_copied_card_and_ignores_external_links() {
    let dir = tempdir().unwrap();
    let mut row = record(ONE, "cancelled");
    let recorded = format!("/old-state/scouts/{ONE}");
    row["profile"] = "scout".into();
    row["scout"] = json!({"dropBoxPath":recorded,"reportPath":format!("{recorded}/card.md"),
        "canary":{"status":"verified","verifiedAt":AT},"reportState":"missing","transport":"interactive-pty"});
    catalog(&dir, &[row]);
    let path = format!("scouts/{ONE}/card.md");
    let content = "QUESTION\nReady?\nVERDICT\nSUPPORTED\nBASIS\ndirect-test\nFINDING\nVerified on the copy.\nEVIDENCE\n- test\nCOVERAGE\nfixture";
    write(&dir, &path, content);
    let model = Model::new(open(&dir));
    let fleet = call(&model, "fleet.snapshot", json!({}));
    let view = &fleet["snapshot"]["threads"][0];
    assert_eq!(view["record"]["latestPreview"], "Verified on the copy.");
    assert_eq!(view["workerTruth"]["completedTurns"], 1);
    assert_eq!(view["workerTruth"]["taskOutcome"], "succeeded");
    let external = tempdir().unwrap();
    write(&external, "card.md", content);
    fs::remove_file(dir.path().join(&path)).unwrap();
    std::os::unix::fs::symlink(external.path().join("card.md"), dir.path().join(&path)).unwrap();
    assert_eq!(
        open(&dir).list().unwrap()[0]["scout"]["reportState"],
        "missing"
    );
}

#[test]
fn legacy_workspace_child_uses_the_bounded_peer_worktree_controller() {
    use sha2::{Digest, Sha256};
    let dir = tempdir().unwrap();
    let mut parent = record(ONE, "exited");
    parent["kind"] = "orchestrator".into();
    let mut child = record(TWO, "exited");
    child["parentSessionId"] = ONE.into();
    catalog(&dir, &[parent, child]);
    let cwd = format!("/work/{}", "雪".repeat(300));
    let primary = format!("workspace:{cwd}");
    let peer = format!("{primary}:peer:{ONE}");
    let scope = json!({"kind":"workspace","cwd":cwd});
    let binding = json!({"key":peer,"kind":"peer","sessionId":ONE,"provider":"codex","cwd":cwd,
        "sandbox":"read-only","scope":scope,"createdAt":AT,"updatedAt":AT,
        "grant":{"subjectSessionId":ONE,"scope":scope,"capabilities":["thread.read"]}});
    write(
        &dir,
        "orchestration/bindings.jsonl",
        format!("{}\n", jsjson::stringify(&binding).unwrap()),
    );
    let model = Model::new(open(&dir));
    let owners = call(&model, "fleet.orchestratorOwnership", json!({}));
    let views = call(&model, "fleet.workerCoordination", json!({}));
    let bounded = |key: &str| {
        format!(
            "{}:sha256:{:x}",
            jsjson::utf16_slice(key, 0, Some(171)),
            Sha256::digest(key)
        )
    };
    let key = bounded(&peer);
    let id = format!("orchestrator:{key}");
    assert_eq!(jsjson::utf16_len(&id), 256);
    assert_eq!(owners[0]["controllerId"], id);
    assert_eq!(views[0]["origin"]["creatorControllerId"], id);
    assert_eq!(
        views[0]["currentController"],
        json!({
            "controllerId":id, "familyId":format!("orchestrator:{}",bounded(&primary)),
            "scope":format!("worktree:{key}")
        })
    );
}
