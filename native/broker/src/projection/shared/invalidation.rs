use super::*;
use crate::projection::{agents::Agents, sessions::Sessions};
use serde_json::json;
use std::{fs, io::Write, path::Path};
use tempfile::TempDir;

const ACTOR: &str = "00000000-0000-4000-8000-000000000003";
const WORKER: &str = "00000000-0000-4000-8000-000000000001";
const JOURNAL: &str = "orchestration/worker-coordination-v1.jsonl";
const CATALOG: &str = "sessions/catalog.jsonl";

fn row(path: &str, n: usize) -> Value {
    let seed = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/store/ts");
    let bytes = fs::read(seed.join(path)).unwrap();
    jsjson::parse_slice(bytes.split(|b| *b == b'\n').nth(n).unwrap()).unwrap()
}
fn append(root: &Path, path: &str, row: &Value) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .unwrap();
    writeln!(f, "{}", jsjson::stringify(row).unwrap()).unwrap();
    f.sync_all().unwrap();
}
fn seed() -> (TempDir, Arc<Shared>, Sessions, Agents) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bindings = "orchestration/bindings.jsonl";
    append(root, bindings, &row(bindings, 0));
    append(root, CATALOG, &row(CATALOG, 3));
    append(root, JOURNAL, &row(JOURNAL, 0));
    fs::write(
        root.join("config.json"),
        r#"{"threadRetention":{"maxAgeDays":null}}"#,
    )
    .unwrap();
    let shared = Shared::new(Arc::new(ReadContext {
        state_dir: root.to_owned(),
    }));
    let sessions = Sessions::from_shared(shared.clone()).unwrap();
    let agents = Agents::new(shared.clone());
    (dir, shared, sessions, agents)
}
fn params() -> Value {
    json!({"actorSessionId":ACTOR,"view":"all","limit":50})
}

#[test]
fn sessions_catalog_retention_truth_and_fleet_follow_commits() {
    let (dir, shared, sessions, agents) = seed();
    let old = sessions.record_arc(WORKER).unwrap().unwrap();
    let mut retained = None;
    let before = sessions.fleet_snapshot(None, &mut retained).unwrap();
    assert_eq!(
        before["snapshot"]["threads"][0]["workerTruth"]["state"],
        "interrupted"
    );
    assert_eq!(
        agents.events(&params()).unwrap()["state"][0]["truth"]["state"],
        "interrupted"
    );
    let _ = sessions.execution_health().unwrap();
    let audit = || {
        sessions.activity(Some((WORKER, false, 0, 1))).unwrap()["events"][0]["sourceKey"].clone()
    };
    let key = audit();
    assert!(key.is_string());
    let mut changed = row(CATALOG, 3);
    changed["eventId"] = uuid::Uuid::new_v4().to_string().into();
    changed["snapshot"]["name"] = "second".into();
    changed["snapshot"]["executionState"] = "failed".into();
    changed["snapshot"]["exitCode"] = 1.into();
    changed["snapshot"]["updatedAt"] = "2001-01-01T00:00:00Z".into();
    append(dir.path(), CATALOG, &changed);
    shared.invalidate(Cache::Catalog);
    assert_eq!(key, audit());
    assert!(old.get("name").is_none());
    assert_eq!(
        sessions.record_arc(WORKER).unwrap().unwrap()["name"],
        "second"
    );
    assert_eq!(sessions.list().unwrap()[0]["name"], "second");
    assert_eq!(
        sessions.local_snapshot(0).unwrap()["workers"][0]["lifecycle"]["state"],
        "failed"
    );
    let next = sessions
        .fleet_snapshot(before["version"].as_str(), &mut retained)
        .unwrap();
    assert_ne!(before["version"], next["version"]);
    assert_eq!(
        next["snapshot"]["threads"][0]["workerTruth"]["state"],
        "failed"
    );
    assert_eq!(
        agents.events(&params()).unwrap()["state"][0]["truth"]["state"],
        "failed"
    );
    let inbox = agents.notifications(&params()).unwrap();
    assert!(
        inbox["notifications"][0]["summary"]
            .as_str()
            .unwrap()
            .starts_with("second:")
    );
    fs::write(dir.path().join("config.json"),r#"{"threadRetention":{"maxAgeDays":1},"containerRuntime":{"slots":7},"budget":{"maxJobs":9}}"#).unwrap();
    shared.invalidate(Cache::Config);
    assert_eq!(sessions.list().unwrap(), json!([]));
    assert!(sessions.record_arc(WORKER).unwrap().is_none());
    assert_eq!(sessions.execution_health().unwrap()["slots"]["capacity"], 7);
    assert_eq!(sessions.worker_coordination().unwrap(), json!([]));
    assert_eq!(sessions.activity(None).unwrap()["retained"], 0);
    assert_eq!(
        agents.budget(&params()).unwrap()["declaration"]["maxJobs"],
        9
    );
    assert_eq!(agents.events(&params()).unwrap()["state"], json!([]));
    assert_eq!(agents.notifications(&params()).unwrap(), inbox);
}

#[test]
fn agents_and_activity_share_replay_after_both_have_read() {
    let (dir, shared, sessions, agents) = seed();
    let p = params();
    let mut retained = None;
    let before = sessions.fleet_snapshot(None, &mut retained).unwrap();
    let prior = sessions.activity(None).unwrap();
    assert_eq!(agents.events(&p).unwrap()["returned"], 0);
    let inbox = agents.notifications(&p).unwrap();
    assert_eq!(inbox["pending"], 1);
    let mut update = row(JOURNAL, 1);
    update["subjects"][0]["lease"]["state"] = "orphaned".into();
    update["subjects"][0]["lease"]["controller"]["controllerId"] = "another".into();
    append(dir.path(), JOURNAL, &update);
    shared.invalidate(Cache::Replay);
    let page = agents.events(&p).unwrap();
    assert_eq!(page["returned"], 5);
    assert_eq!(page["state"].as_array().unwrap().len(), 1);
    assert_eq!(page["state"][0]["leaseState"], "orphaned");
    assert_eq!(page["state"][0]["lastOrdinal"], 5);
    assert_eq!(agents.notifications(&p).unwrap(), inbox);
    assert_eq!(sessions.worker_coordination().unwrap()[0]["orphaned"], true);
    let next = sessions
        .fleet_snapshot(before["version"].as_str(), &mut retained)
        .unwrap();
    assert_eq!(
        next["snapshot"]["threads"][0]["coordination"]["orphaned"],
        true
    );
    assert!(
        sessions.activity(None).unwrap()["retained"]
            .as_u64()
            .unwrap()
            > prior["retained"].as_u64().unwrap()
    );
    append(dir.path(), JOURNAL, &update);
    shared.invalidate(Cache::Replay);
    assert_eq!(
        agents.events(&p).unwrap_err().code,
        "DUPLICATE_TRANSACTION_ID"
    );
    let error = sessions.activity(None).unwrap_err();
    assert_eq!(error.code(), "DUPLICATE_TRANSACTION_ID");
    assert_eq!(error.line(), Some(3));
    fs::write(dir.path().join(JOURNAL), "").unwrap();
    shared.invalidate(Cache::Replay);
    assert_eq!(agents.events(&p).unwrap()["returned"], 0);
    assert_eq!(
        sessions.activity(None).unwrap()["retained"],
        prior["retained"]
    );
}

fn transaction() -> Value {
    json!({"schemaVersion":1,"recordType":"worker-coordination.transaction",
        "transactionId":uuid::Uuid::new_v4(),"persistedAt":"2026-12-15T00:00:00.000Z"})
}

#[test]
fn report_then_audit_keeps_cursor_and_matches_typescript() {
    let oracle = jsjson::parse(include_str!(
        "../../../tests/oracles/p2-replay/expected.json"
    ))
    .unwrap();
    let expected = &oracle["activity"];
    for mode in ["missing", "created", "staged", "stored"] {
        let (dir, shared, sessions, _) = seed();
        let root = dir.path();
        let journal = root.join("activity");
        if matches!(mode, "staged" | "stored") {
            fs::create_dir(&journal).unwrap();
        }
        let seed = row(JOURNAL, 1);
        let mut report = transaction();
        report["subjects"] = seed["subjects"].clone();
        report["events"] = json!([seed["events"][0]]);
        append(root, JOURNAL, &report);
        if mode == "stored" {
            let mut first = expected["before"][0].clone();
            first["observedAt"] = first["occurredAt"].clone();
            append(root, "activity/activity.jsonl", &first);
        }
        shared.invalidate(Cache::Replay);
        let page = |session, after| {
            sessions
                .activity(Some((WORKER, session, after, 100)))
                .unwrap()
        };
        let original = page(false, 0);
        let cursor = original["events"][0]["sequence"].as_u64().unwrap();
        if mode == "created" {
            fs::create_dir(&journal).unwrap();
        }
        let mut audit = transaction();
        audit["audits"] = seed["audits"].clone();
        append(root, JOURNAL, &audit);
        shared.invalidate(Cache::Replay);
        shared.invalidate(Cache::Catalog);
        let next = page(true, cursor);
        assert_eq!(page(false, cursor), next);
        assert_eq!(page(false, 0)["events"][0], original["events"][0], "{mode}");
        let mut result =
            json!({"before":original["events"],"next":next["events"],"health":next["health"]});
        for key in ["before", "next"] {
            assert!(valid_datetime(
                result[key][0]["observedAt"].as_str().unwrap()
            ));
            result[key][0]["observedAt"] = "<time>".into();
        }
        assert_eq!(
            jsjson::stringify(&result).unwrap(),
            jsjson::stringify(expected).unwrap(),
            "{mode}"
        );
        assert_eq!(journal.exists(), mode != "missing");
        assert_eq!(journal.join("activity.jsonl").exists(), mode == "stored");
    }
}

#[test]
fn terminal_settlement_survives_unrelated_append_rename_and_handoff() {
    let (dir, shared, _, agents) = seed();
    let read = || agents.notifications(&params()).unwrap();
    let delivered = read();
    assert_eq!(delivered["pending"], 1);
    assert_eq!(
        delivered["notifications"][0]["controllerId"],
        "orchestrator:fleet"
    );
    assert!(delivered["notifications"][0]["id"].is_string());
    append(dir.path(), JOURNAL, &transaction());
    shared.invalidate(Cache::Replay);
    assert_eq!(read(), delivered);
    let mut renamed = row(CATALOG, 3);
    renamed["eventId"] = json!(uuid::Uuid::new_v4());
    renamed["snapshot"]["name"] = "renamed".into();
    append(dir.path(), CATALOG, &renamed);
    shared.invalidate(Cache::Catalog);
    assert_eq!(agents.retained_sessions().unwrap()[0]["name"], "renamed");
    assert_eq!(read(), delivered);
    let mut handoff = row(JOURNAL, 1);
    handoff["subjects"][0]["lease"]["controller"]["controllerId"] = "other".into();
    append(dir.path(), JOURNAL, &handoff);
    shared.invalidate(Cache::Replay);
    assert_eq!(
        agents.events(&params()).unwrap()["state"][0]["controllerId"],
        "other"
    );
    assert_eq!(read(), delivered);
}

#[test]
fn event_page_and_summary_stay_pinned_when_each_read_crosses_a_commit() {
    let (dir, shared, _, agents) = seed();
    let ticks = AtomicU64::default();
    for n in 0..5 {
        let page = agents
            .events_at(&params(), || {
                // The clock is sampled between summary and page selection.
                ticks.fetch_add(1, Ordering::SeqCst);
                let mut change = transaction();
                let mut report = row(JOURNAL, 1)["events"][0].clone();
                report["eventId"] = format!("report-{n}").into();
                report["ordinal"] = (n + 1).into();
                change["events"] = json!([report]);
                append(dir.path(), JOURNAL, &change);
                shared.invalidate(Cache::Replay);
                now_ms()
            })
            .unwrap();
        assert_eq!(page["state"][0]["lastOrdinal"], n);
        assert_eq!(page["returned"], n);
        assert_eq!(page["nextCursor"], n);
    }
    assert_eq!(ticks.load(Ordering::SeqCst), 5);
    assert_eq!(agents.events(&params()).unwrap()["returned"], 5);
}

mod publication;

#[test]
fn failed_shadow_catch_up_can_retry_without_reissuing_deliveries() {
    let (dir, shared, _, agents) = seed();
    let inbox = dir
        .path()
        .join("orchestration/orchestrator-notifications-v1.jsonl");
    fs::write(&inbox, "malformed\n").unwrap();
    assert!(agents.notifications(&params()).is_err());
    fs::write(inbox, "").unwrap();
    shared.invalidate(Cache::Replay);
    let delivered = agents.notifications(&params()).unwrap();
    assert_eq!(delivered["pending"], 1);
    shared.invalidate(Cache::Catalog);
    assert_eq!(agents.notifications(&params()).unwrap(), delivered);
}
