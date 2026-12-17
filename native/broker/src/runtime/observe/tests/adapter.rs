//! Use recorded outputs of the TS spine primitives as the merge seam.
//! These tests exercise observation policy, not PTY rendering.
use super::*;
use std::sync::LazyLock;
static CASES: LazyLock<Value> = LazyLock::new(|| jsjson::parse(PURE).unwrap());

struct Recorded {
    row: &'static Value,
}
fn fault_case(tail: &BoundedReplayTail) -> &'static Value {
    list(&CASES["faults"])
        .iter()
        .find(|r| r["tail"]["text"] == tail.text && r["tail"]["truncated"] == tail.truncated)
        .unwrap()
}

impl ReplayDigest for Recorded {
    fn new(_: usize) -> Self {
        Self { row: &Value::Null }
    }
    fn append_bytes(&mut self, chunk: &[u8]) {
        self.row = list(&CASES["surfaces"])
            .iter()
            .find(|r| text(&r["raw"]).as_bytes() == chunk)
            .unwrap();
    }
    fn reset(&mut self, replay: &str) {
        self.append_bytes(replay.as_bytes());
    }
    fn frame_text(&self) -> std::borrow::Cow<'_, str> {
        text(&self.row["history"]).into()
    }
    fn input_frame_text(&self) -> &str {
        text(&self.row["input"])
    }
    fn current_screen(&self) -> Option<&str> {
        self.row["screen"].as_str()
    }
    fn stripped_tail(&self, _: usize) -> BoundedReplayTail {
        unreachable!()
    }
    fn token_count(&self) -> Option<u64> {
        None
    }
    fn version(&self) -> u64 {
        1
    }
    fn codex_work_cycle(&self) -> Option<ProviderWorkCycle> {
        None
    }
    fn marker_terminal_activity(&self, provider: &str) -> &'static str {
        assert_eq!(self.row["provider"], provider);
        text(&self.row["activity"])
    }
    fn frame_composer_state(provider: &str, frame: &str, modal_open: bool) -> Value {
        let r = list(&CASES["surfaces"])
            .iter()
            .find(|r| r["provider"] == provider && r["frame"] == frame)
            .unwrap();
        assert_eq!(r["composer"]["modalOpen"], modal_open);
        r["composer"].clone()
    }
    fn frame_input_ready(provider: &str, frame: &str) -> bool {
        let r = list(&CASES["surfaces"])
            .iter()
            .find(|r| r["provider"] == provider && r["input"] == frame)
            .unwrap();
        r["ready"] == true
    }
    fn detect_provider_limit(tail: &BoundedReplayTail) -> Option<Value> {
        fault_case(tail).get("limit").cloned()
    }
    fn detect_session_fault(tail: &BoundedReplayTail) -> Option<Value> {
        fault_case(tail).get("fault").cloned()
    }
    fn frame_fallback_result(_: &str) -> String {
        unreachable!()
    }
    fn terminal_fallback_result(_: &str) -> String {
        unreachable!()
    }
}

type Adapter = WorkerTurnObservationAdapter<Recorded>;
#[test]
fn typescript_composer_on_recorded_replay_digest() {
    let mut replay = Adapter::create_replay(4096);
    for case in list(&CASES["surfaces"]) {
        replay.append_bytes(text(&case["raw"]).as_bytes());
        let provider = text(&case["provider"]);
        golden(&Adapter::composer(provider, &replay), &case["expected"]);
        assert!(replay.work_cycle(provider).is_none());
    }
}

#[test]
fn typescript_limits_precede_faults_and_preserve_tail_provenance() {
    for case in list(&CASES["faults"]) {
        let t = BoundedReplayTail {
            text: text(&case["tail"]["text"]).to_owned(),
            truncated: case["tail"]["truncated"] == true,
        };
        golden(
            &Adapter::fatal_termination(&t, "2026-12-16T00:00:00.000Z").unwrap_or_default(),
            &case["expected"],
        );
    }
    for case in list(&CASES["truncation"]) {
        assert_eq!(
            Adapter::truncate_result(&"🦀".repeat(2200), index(&case["max"]) as usize),
            case["expected"]
        );
    }
}
