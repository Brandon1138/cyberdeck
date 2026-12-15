//! TS fixtures include the dispatch errors and every committed notification
//! byte. Only substitute the private state path and random sidecar filename.
use base64::{Engine, engine::general_purpose::STANDARD};
use cyberdeck_broker::{
    jsjson::{self, Document},
    methods::notify::{Feed, Runtime},
    store::{OrchestratorNotificationStore as Inbox, notifications::Stamps},
};
use parking_lot::Mutex;
use serde_json::{Value, json, value::RawValue};
use std::{collections::VecDeque, fs, path::Path, sync::Arc};

const LOG: &str = "orchestration/orchestrator-notifications-v1.jsonl";
const CID: &str = "orchestrator:fleet";
const ACTOR: &str = "00000000-0000-4000-8000-000000000003";
fn source() -> Document {
    jsjson::document(include_str!("oracles/p2-notify/expected.json")).unwrap()
}
fn oracle() -> Document {
    jsjson::document(include_str!("oracles/p2-notify/fixes.json")).unwrap()
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}
fn raw(value: &Value) -> Box<RawValue> {
    RawValue::from_string(jsjson::stringify(value).unwrap()).unwrap()
}
fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, entry) in source()["seed"].as_object().unwrap() {
        if let Some(body) = entry["body"].as_str() {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
    }
    dir
}
struct Clock(Mutex<VecDeque<String>>);
impl Runtime for Clock {}
impl Stamps for Clock {
    fn now(&self) -> String {
        "2026-12-15T00:00:00.000Z".into()
    }
    fn id(&self) -> String {
        self.0.lock().pop_front().expect("unexpected write")
    }
}
fn service(root: &Path, step: &Value) -> Arc<Feed> {
    let ids = step["ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| text(id).to_owned())
        .collect();
    let clock = Arc::new(Clock(Mutex::new(ids)));
    Arc::new(Feed::with_ports(root, clock.clone(), clock))
}

#[tokio::test]
async fn instruction_schema_and_syntax_have_distinct_dispatch_errors() {
    let dir = fixture();
    let feed = Arc::new(Feed::open(dir.path()));
    let file = dir.path().join("orchestration/instructions.jsonl");
    for case in oracle()["errors"].as_array().unwrap() {
        fs::write(&file, text(&case["body"])).unwrap();
        let err = feed
            .clone()
            .dispatch(text(&case["method"]), raw(&case["params"]))
            .await
            .unwrap_err();
        assert_eq!(err.code, case["code"]);
        assert_eq!(err.message, case["message"]);
        assert_eq!(fs::read_to_string(&file).unwrap(), case["body"]);
    }
}

#[tokio::test]
async fn notice_rename_error_keeps_committed_log_and_matches_node() {
    let dir = fixture();
    let root = dir.path();
    let path = root.join(format!("orchestrators/{ACTOR}"));
    fs::create_dir_all(path.join("notice.json")).unwrap();
    let cases = oracle();
    let case = &cases["notice"];
    let feed = service(root, case);
    let response = || {
        feed.clone()
            .dispatch(text(&case["method"]), raw(&case["params"]))
    };
    let err = response().await.unwrap_err();
    assert_eq!(err.code, case["code"]);
    let temp_id = err
        .message
        .split_once(".notice.json.")
        .unwrap()
        .1
        .split_once(".tmp")
        .unwrap()
        .0;
    assert_eq!(uuid::Uuid::parse_str(temp_id).unwrap().get_version_num(), 4);
    let message = err
        .message
        .replace(root.to_str().unwrap(), "<state>")
        .replace(temp_id, "<uuid>");
    assert_eq!(message, case["message"]);
    assert_eq!(fs::read_dir(path).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(root.join(LOG)).unwrap(), case["bytes"]);
    assert_eq!(response().await.unwrap(), json!({}));
    assert_eq!(fs::read_to_string(root.join(LOG)).unwrap(), case["bytes"]);
}

#[tokio::test]
async fn malformed_utf8_and_torn_tail_match_ts_bytes_and_restart() {
    let dir = fixture();
    let root = dir.path();
    let cases = oracle();
    let case = &cases["repaired"];
    let path = root.join(LOG);
    let mut broken = fs::read(&path).unwrap();
    let index = broken.windows(5).position(|w| w == b"first").unwrap();
    broken[index] = 0xff;
    fs::write(&path, broken).unwrap();
    service(root, case)
        .dispatch("agent.notifications.configure", raw(&case["configure"]))
        .await
        .unwrap();
    assert_eq!(
        fs::read(&path).unwrap(),
        STANDARD.decode(text(&case["bytes"])).unwrap()
    );
    let inbox = Inbox::load(root).unwrap();
    assert_eq!(inbox.boundary.lines, 4);
    assert_eq!(
        inbox.list_pending(CID, 0, 1, None, None)[0]["summary"],
        case["summary"]
    );
}

// Start at a TS cut by applying the oracle's journal deltas. Only replay the
// operation under test, keeping all random IDs and cursors identical.
fn before(root: &Path, steps: &[Value]) -> String {
    let mut log = fs::read_to_string(root.join(LOG)).unwrap();
    for step in steps {
        let delta = &step["changes"][LOG];
        if let Some(body) = delta["body"].as_str() {
            log = body.to_owned();
        } else if let Some(suffix) = delta["append"].as_str() {
            log += suffix;
        }
    }
    fs::write(root.join(LOG), &log).unwrap();
    log
}

#[tokio::test]
async fn accepted_old_progress_replay_cannot_replace_or_reopen() {
    let dir = fixture();
    let root = dir.path();
    let source = source();
    let steps = source["steps"].as_array().unwrap();
    let mut log = before(root, &steps[..31]);
    let first = &steps[31];
    let newer = &steps[32];
    let feed = service(
        root,
        &json!({"ids":[first["ids"][0],first["ids"][1],newer["ids"][0],
        newer["ids"][1],steps[34]["ids"][0]]}),
    );
    let event = |step: &Value, code: &str| {
        feed.append_worker_notification(&step["params"], &json!({"code":code}))
            .unwrap()
    };
    assert_eq!(event(first, "rejected"), Value::Null);
    event(first, "accepted");
    event(newer, "superseded");
    assert_eq!(event(first, "accepted"), Value::Null);
    log += text(&first["changes"][LOG]["append"]);
    log += text(&newer["changes"][LOG]["append"]);
    assert_eq!(fs::read_to_string(root.join(LOG)).unwrap(), log);
    feed.clone()
        .dispatch("agent.notifications.read", raw(&steps[34]["params"]))
        .await
        .unwrap();
    let acked = fs::read(root.join(LOG)).unwrap();
    assert_eq!(event(first, "accepted"), Value::Null);
    assert_eq!(fs::read(root.join(LOG)).unwrap(), acked);
    assert_eq!(Inbox::load(root).unwrap().pending_count(CID), 0);
}

#[test]
fn unrelated_broken_attention_file_cannot_suppress_committed_handoff() {
    let dir = fixture();
    let root = dir.path();
    let source = source();
    let steps = source["steps"].as_array().unwrap();
    let step = &steps[33];
    let log = before(root, &steps[..33]);
    let feed = service(root, step);
    let folder = root.join("orchestration/attention-v1");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(format!("{}.json", "a".repeat(64))), "{").unwrap();
    let mut result = step["params"].clone();
    result["committed"] = false.into();
    feed.append_handoff_notifications(&result).unwrap();
    assert_eq!(fs::read_to_string(root.join(LOG)).unwrap(), log);
    result["committed"] = true.into();
    feed.append_handoff_notifications(&result).unwrap();
    assert_eq!(
        fs::read_to_string(root.join(LOG)).unwrap(),
        log + text(&step["changes"][LOG]["append"])
    );
    assert_eq!(feed.recover().unwrap_err().code, "ATTENTION_CORRUPT");
}
