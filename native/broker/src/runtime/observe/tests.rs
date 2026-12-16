use super::*;
use crate::{jsjson, store::AgentActivityStore};
use serde_json::json;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tempfile::{TempDir, tempdir};

const PURE: &str = include_str!("../../../tests/oracles/rt-observe/pure.json");
const CLAUDE: &str = include_str!("../../../tests/oracles/rt-observe/claude.json");
const CODEX: &str = include_str!("../../../tests/oracles/rt-observe/codex.json");
const INSTRUCTION: &str = "40000000-0000-4000-8000-000000000004";

fn bytes(v: &Value) -> String {
    jsjson::stringify(v).unwrap()
}
fn golden(actual: &Value, expected: &Value) {
    assert_eq!(actual, expected);
    assert_eq!(bytes(actual), bytes(expected));
}

#[test]
fn typescript_models_budgets_activity_clear() {
    let pure = jsjson::parse(PURE).unwrap();
    for row in list(&pure["lines"]) {
        let line = text(&row["line"]);
        let frame = jsjson::document(line).unwrap();
        golden(&Value::Array(claude_activity(&frame)), &row["claude"]);
        golden(&Value::Array(codex_activity(&frame)), &row["codex"]);
        assert_eq!(is_claude_clear_line(line), row["rawClear"]);
        assert_eq!(is_claude_clear_frame(&frame), row["clear"]);
        for name in ["claude", "codex", "cursor", "antigravity"] {
            golden(
                &observed_model(name, line).unwrap_or_default(),
                &row[format!("{name}Model")],
            );
        }
        for (window, key) in [
            (BudgetWindow::Session, "session"),
            (BudgetWindow::Weekly, "weekly"),
        ] {
            golden(
                &codex_budget_telemetry(line, window, "unused").unwrap_or_default(),
                &row[key],
            );
        }
    }
}

#[test]
fn typescript_progress_startup_and_fallback() {
    let pure = jsjson::parse(PURE).unwrap();
    let mut progress = CodexScreenProgress::default();
    for r in list(&pure["progress"]) {
        assert_eq!(progress.observe(text(&r["frame"])), r["revision"]);
    }
    progress.reset();
    assert_eq!(progress.observe(""), 0);
    for r in list(&pure["starting"]) {
        assert_eq!(codex_starting(text(&r["frame"])), r["value"]);
    }
    for r in list(&pure["fallback"]) {
        let failure = NativeFailure {
            status: "missing",
            reason: "NATIVE_SOURCE_MISSING",
        };
        let observed = unavailable_host(
            &r["input"],
            &Value::Null,
            false,
            failure,
            None,
            text(&r["input"]["createdAt"]),
        );
        golden(&observed, &r["expected"]);
        let provider = text(&r["input"]["provider"]);
        assert!(
            observed_model(
                provider,
                r#"{"type":"turn_context","payload":{"model":"fake"}}"#
            )
            .is_none()
        );
        assert!(text(&r["label"]).starts_with('~'));
        let closed = unavailable_host(
            &r["input"],
            &json!({"completedTurns":1}),
            false,
            failure,
            None,
            "now",
        );
        assert_eq!(closed["turns"], json!([]));
    }
}

#[test]
fn typescript_preview_classification_and_panes() {
    let pure = jsjson::parse(PURE).unwrap();
    for pair in list(&pure["noise"]) {
        assert_eq!(
            line_noise_reason(text(&pair[0]), true),
            pair[1].as_str(),
            "{}",
            pair[0]
        );
    }
    for pair in list(&pure["markdown"]) {
        assert_eq!(strip_markdown(text(&pair[0])), pair[1]);
    }
    for case in list(&pure["previews"]) {
        let input = if let Some(name) = case["name"].as_str() {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/preview")
                .join(name);
            json!({"replay":fs::read_to_string(path).unwrap()})
        } else {
            case["input"].clone()
        };
        golden(&conversation_preview(&input), &case["expected"]);
    }
}

#[derive(Default)]
struct History {
    instructions: Vec<Value>,
    events: Vec<Value>,
}
impl NativeHistory for History {
    fn instructions(&mut self, _: &str) -> Result<Vec<Value>> {
        Ok(self.instructions.clone())
    }
    fn thread(&mut self, _: &str, after: u64, limit: usize) -> Result<Value> {
        let events = self
            .events
            .iter()
            .filter(|e| index(&e["cursor"]) > after)
            .take(limit)
            .collect::<Vec<_>>();
        let next = events.last().map(|e| index(&e["cursor"])).unwrap_or(after);
        Ok(json!({"events":events,"nextCursor":next}))
    }
}

struct Fixture {
    tmp: TempDir,
    case: Value,
    session: Value,
    source: ContainerNativeSource,
    path: PathBuf,
}
impl Fixture {
    fn new(raw: &str) -> Self {
        let tmp = tempdir().unwrap();
        let case = jsjson::parse(&raw.replace("<root>", tmp.path().to_str().unwrap())).unwrap();
        let session = case["session"].clone();
        let source = ContainerNativeSource::new(tmp.path().join("containers"));
        let path = source
            .state_root(text(&session["id"]))
            .unwrap()
            .join(text(&case["relative"]));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        Self {
            tmp,
            case,
            session,
            source,
            path,
        }
    }
    fn append(&self, chunk: impl AsRef<[u8]>) {
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.path)
            .unwrap()
            .write_all(chunk.as_ref())
            .unwrap();
    }
    fn step(&self, i: usize) {
        self.append(text(&self.case["steps"][i]["chunk"]));
    }
    fn read(&mut self) -> Result<Value> {
        self.source.read(&self.session, BudgetWindow::Session)
    }
    fn binding(&self) -> PathBuf {
        self.source.binding_path(text(&self.session["id"])).unwrap()
    }
}

fn roundtrip(raw: &str) {
    let mut f = Fixture::new(raw);
    let cursors = f.tmp.path().join("cursors");
    let journal = f.tmp.path().join("activity");
    let mut history = History {
        instructions: vec![json!({"id":INSTRUCTION,"expectedTurn":1,"status":"submitted"})],
        ..Default::default()
    };
    let mut calls = Vec::new();
    for i in 0..3 {
        f.step(i);
        let step = &f.case["steps"][i];
        let mut sink = |_: &str, key: &str, message: Value| {
            calls.push((key.to_owned(), message));
            Ok(())
        };
        let projection = f.source.refresh(&f.session, Some(&mut sink)).unwrap();
        let snapshot = projection.snapshot(BudgetWindow::Session).unwrap();
        golden(&snapshot, &step["snapshot"]);
        let prepared = projection
            .prepare(&json!({"turns":[],"completedTurns":0}), 1)
            .unwrap();
        golden(&prepared.observation, &step["observation"]);
        let count = calls.len();
        let mut never = |_: &str, _: &str, _: Value| panic!("unchanged source replayed");
        let unchanged = f.source.refresh(&f.session, Some(&mut never)).unwrap();
        golden(
            &unchanged.snapshot(BudgetWindow::Session).unwrap(),
            &snapshot,
        );
        assert_eq!(calls.len(), count);
        if i == 2 {
            continue;
        }
        let mut recorder = AgentActivityStore::open_writable(&journal).unwrap();
        let mut capture = TurnNativeCapture::new(&cursors, &mut recorder, &mut history);
        if i == 0 {
            let (pending, n) = prepared.running.unwrap();
            capture.capture_running(&f.session, &pending, n);
        } else {
            let t = &snapshot["turns"][0];
            let receipt = json!({"cursor":2,"data":{"nativeActivity":t["data"]["nativeActivity"],"turnNumber":1,
                "semanticTurnId":format!("{}:{}",text(&f.session["provider"]),text(&t["providerTurnId"])),
                "providerOccurredAt":t["providerOccurredAt"]}});
            capture
                .capture_completed(&f.session, &receipt, None)
                .unwrap();
            capture
                .capture_completed(&f.session, &receipt, None)
                .unwrap();
        }
    }
    assert_eq!(
        calls.len(),
        calls
            .iter()
            .map(|(k, _)| k)
            .collect::<std::collections::HashSet<_>>()
            .len()
    );
    assert!(!calls.is_empty());
    assert_eq!(fs::read_to_string(f.binding()).unwrap(), f.case["binding"]);
    let cursor = cursors.join(text(&f.case["name"]));
    let meta = f.path.metadata().unwrap();
    let raw = fs::read_to_string(&cursor).unwrap();
    assert_eq!(
        raw.replace(&format!("\"device\":{}", meta.dev()), "\"device\":0")
            .replace(&format!("\"inode\":{}", meta.ino()), "\"inode\":0"),
        f.case["cursor"]
    );
    let binding = f.binding();
    let modes = [
        binding.as_path(),
        binding.parent().unwrap(),
        &cursor,
        &cursors,
    ]
    .map(|p| p.metadata().unwrap().permissions().mode() & 0o777);
    assert_eq!(json!(modes), f.case["modes"]);
    let mut normalized = String::new();
    for line in fs::read_to_string(journal.join("activity.jsonl"))
        .unwrap()
        .lines()
    {
        let mut row = jsjson::parse(line).unwrap();
        assert_eq!(bytes(&row), line);
        assert!(uuid(&row["eventId"]));
        if !matches!(text(&row["kind"]), "provider.turn" | "tool.invocation") {
            row["eventId"] = "<random>".into();
        }
        assert!(native_timestamp(&row["observedAt"]).is_some());
        row["observedAt"] = "<clock>".into();
        normalized += &bytes(&row);
        normalized.push('\n');
    }
    assert!(!normalized.contains("PRIVATE_INPUT"));
    assert_eq!(normalized, f.case["journal"]);
    f.source.drop_binding(text(&f.session["id"])).unwrap();
    assert!(!binding.exists() && f.path.exists());
}
#[test]
fn typescript_claude_stop_hook_and_capture_restart() {
    roundtrip(CLAUDE);
}
#[test]
fn typescript_codex_abort_phantom_and_capture_restart() {
    roundtrip(CODEX);
}
mod adapter;
mod recovery;
