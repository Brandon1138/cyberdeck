//! The service against the real stores and the real instruction queue. Only
//! the terminal is scripted, and it outlives every simulated crash.
use super::{pump::GRACE_MS, *};
use crate::{
    jsjson,
    methods::notify::Runtime,
    paths::AppPaths,
    projection::{context::ReadContext, sessions::Sessions},
    store::{matters::Ended, notifications::Stamps},
};
use std::{
    collections::HashSet,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

mod crashes;

const T0: u64 = 1_765_756_800_000;
const A: &str = "a0000000-0000-4000-8000-00000000000a";
const B: &str = "b0000000-0000-4000-8000-00000000000b";
const C: &str = "c0000000-0000-4000-8000-00000000000c";
const S1: &str = "50000000-0000-4000-8000-000000000001";
const S2: &str = "50000000-0000-4000-8000-000000000002";

/// Every terminal in the fleet. It remembers what was typed, as a real one does.
#[derive(Default)]
struct Terminals {
    busy: Mutex<HashSet<String>>,
    typed: Mutex<Vec<(String, String, String)>>,
}
impl Runtime for Terminals {
    fn submit(&self, r: &Value, _: &str) -> Option<MethodResult> {
        let to = str(&r["targetSessionId"]).to_owned();
        if self.busy.lock().contains(&to) {
            return Some(Ok(json!({"state":"queued","hold":"composer-occupied"})));
        }
        let entry = (to, str(&r["messageId"]).into(), str(&r["message"]).into());
        self.typed.lock().push(entry);
        Some(Ok(
            json!({"state":"rendered","at":r["updatedAt"],"expectedTurn":1}),
        ))
    }
}
struct Time(Arc<AtomicU64>);
impl Stamps for Time {
    fn now(&self) -> String {
        Agents::feed_time(self.0.load(Ordering::Relaxed) as i64)
    }
    fn id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

struct World {
    dir: tempfile::TempDir,
    now: Arc<AtomicU64>,
    terminals: Arc<Terminals>,
    service: Matters,
}
fn capabilities() -> Value {
    json!(["thread.read", "thread.enqueue", "workflow.run"])
}
fn binding(key: &str, id: &str) -> Value {
    json!({"key":key,"kind":"peer","sessionId":id,"provider":"claude","cwd":"/work","sandbox":"read-only",
        "scope":{"kind":"fleet"},"grant":{"subjectSessionId":id,"capabilities":capabilities(),"scope":{"kind":"fleet"}},
        "createdAt":"2025-12-15T00:00:00.000Z","updatedAt":"2025-12-15T00:00:00.000Z"})
}
fn key(id: &str) -> String {
    format!("fleet:peer:{id}")
}
fn append(root: &Path, name: &str, row: &Value) {
    use std::io::Write;
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{}", jsjson::stringify(row).unwrap()).unwrap();
}
fn strigoi(session: &str, incarnation: u64) -> Value {
    json!({"key":"resident:strigoi","kind":"resident","sessionId":session,"provider":"codex","cwd":"/work",
        "sandbox":"read-only","scope":{"kind":"fleet"},"resident":{"name":"strigoi","incarnation":incarnation},
        "grant":{"subjectSessionId":session,"capabilities":capabilities(),"scope":{"kind":"fleet"}},
        "createdAt":"2025-12-15T00:00:00.000Z","updatedAt":"2025-12-15T00:00:00.000Z"})
}

impl World {
    fn new() -> Self {
        let mut world = Self::before_strigoi_starts();
        world.strigoi_starts();
        world
    }
    fn strigoi_starts(&mut self) {
        Self::resident(self.dir.path(), |state| {
            state["activeGeneration"] = json!(1);
            state["activeBinding"] = strigoi(S1, 1);
            state["incarnation"] = json!(1);
            state["retainedSessionIds"] = json!([S1]);
        });
        self.restart();
    }
    fn before_strigoi_starts() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (id, name) in [(A, "Alpha"), (B, "Beta"), (C, "Gamma")] {
            append(root, "orchestration/bindings.jsonl", &binding(&key(id), id));
            Self::session(root, id, name, "active");
        }
        Self::session(root, S1, "Strigoi", "active");
        Self::resident(root, |state| {
            state["desired"] = json!("enabled");
            state["selection"] = json!({"provider":"codex","model":"test","cwd":"/work"});
        });
        let now = Arc::new(AtomicU64::new(T0));
        let terminals = Arc::new(Terminals::default());
        let service = Self::boot(root, &now, &terminals);
        Self {
            dir,
            now,
            terminals,
            service,
        }
    }
    fn session(root: &Path, id: &str, name: &str, state: &str) {
        let ended = !matches!(state, "active" | "interrupted");
        let mut record = json!({"provider":"codex","cwd":"/work","detached":true,"sandbox":"read-only",
            "kind":"orchestrator","name":name,"id":id,"generation":1,"createdAt":"2025-12-15T00:00:00.000Z",
            "updatedAt":"2025-12-15T00:00:00.000Z","executionState":state,"attachmentState":"detached",
            "pid":0,"childIds":[]});
        if state == "interrupted" {
            record["executionState"] = json!("cancelled");
            record["attentionState"] = json!("interrupted");
        }
        record["exitCode"] = if ended { json!(0) } else { Value::Null };
        crate::store::SessionStore::new(root).put(&record).unwrap();
    }
    /// One valid revision of Strigoi's own journal, through its real writer.
    fn resident(root: &Path, edit: impl FnOnce(&mut Value)) {
        let store = crate::store::strigoi::StrigoiStore::new(root);
        let mut next = store.read().unwrap();
        let expected = next["revision"].as_u64().unwrap();
        edit(&mut next);
        next["revision"] = json!(expected + 1);
        store
            .compare_and_swap(expected, &format!("m{expected}"), &next)
            .unwrap();
    }
    /// Strigoi is replaced by a new session, as a renewal does it.
    fn renew(&mut self) {
        let root = self.dir.path();
        Self::session(root, S1, "Strigoi", "exited");
        Self::session(root, S2, "Strigoi", "active");
        let packet = json!({"artifactId":"packet","sha256":"a".repeat(64),"coverageId":"coverage"});
        let at = "2025-12-15T00:00:00.000Z";
        Self::resident(root, |state| {
            state["latestPacket"] = packet.clone();
            state["activeBinding"] = strigoi(S2, 2);
            state["incarnation"] = json!(2);
            state["retainedSessionIds"] = json!([S1, S2]);
            state["transition"] = json!({"id":"t1","expectedIncarnation":1,"reason":"renewal","phase":"committed",
                "predecessor":{"sessionId":S1,"incarnation":1,"generation":1},
                "successor":{"sessionId":S2,"incarnation":2,"generation":1},
                "packet":packet,"attempts":0,"requestedAt":at});
        });
        Self::resident(root, |state| {
            state["transition"]["phase"] = json!("complete")
        });
        self.restart();
    }
    /// The same shared registry a live broker builds from its catalog.
    fn boot(root: &Path, now: &Arc<AtomicU64>, terminals: &Arc<Terminals>) -> Matters {
        let ctx = Arc::new(ReadContext {
            state_dir: root.to_owned(),
        });
        let rows = crate::store::SessionStore::new(root).load().unwrap();
        let shared = Sessions::from_retained(ctx, rows).unwrap().shared.clone();
        let feed = Arc::new(Feed::new(
            shared.clone(),
            Arc::new(Agents::new(shared.clone())),
            Arc::new(Time(now.clone())),
            terminals.clone(),
        ));
        let now = now.clone();
        Matters::new(
            shared,
            feed,
            Arc::new(move || Millis(now.load(Ordering::Relaxed))),
        )
    }
    /// The process exits while the broker is watching.
    fn exit(&self, id: &str, name: &str) {
        let root = self.dir.path();
        Self::session(root, id, name, "exited");
        let rows = crate::store::SessionStore::new(root).load().unwrap();
        let row = rows.iter().find(|r| r["id"] == id).unwrap();
        self.service.shared.committed_record(id, Some(row));
    }
    /// All memory is lost. Only files and terminals remain.
    fn restart(&mut self) {
        self.service = Self::boot(self.dir.path(), &self.now, &self.terminals);
    }
    fn later(&self, ms: u64) {
        self.now.fetch_add(ms, Ordering::Relaxed);
    }
    fn call(&self, method: &str, params: &Value) -> MethodResult {
        self.service
            .call(&format!("agent.matter.{method}"), &params.to_string())
    }
    fn open(&self, by: &str, to: &[&str], closes: &str) -> String {
        let view = self
            .call(
                "open",
                &json!({"actorSessionId":by,"requestId":"r","to":to,"subject":"Parser ownership",
                "text":"Which branch has the parser?","closesWhen":closes}),
            )
            .unwrap();
        str(&view["matterId"]).into()
    }
    fn post(&self, by: &str, id: &str, request: &str, mut rest: Value) -> MethodResult {
        rest["actorSessionId"] = json!(by);
        rest["matterId"] = json!(id);
        rest["requestId"] = json!(request);
        self.call("post", &rest)
    }
    fn view(&self, by: &str, id: &str) -> Value {
        self.call("read", &json!({"actorSessionId":by,"matterId":id}))
            .unwrap()
    }
    fn pass(&self) {
        self.service.pass();
    }
    /// The provider accepts whatever was typed, which is how a turn starts.
    fn submit(&self) {
        for session in [A, B, C, S1, S2] {
            for row in self.service.feed.mailbox(session).unwrap() {
                if row["status"] == "rendered" {
                    self.service
                        .feed
                        .instruction_state(&json!({"sessionId":session,"instructionId":row["id"],
                        "state":"submitted","at":row["updatedAt"]}))
                        .unwrap();
                }
            }
        }
    }
    fn settle(&self) {
        self.pass();
        self.submit();
        self.pass();
    }
    fn typed(&self, session: &str) -> Vec<String> {
        self.terminals
            .typed
            .lock()
            .iter()
            .filter(|(to, _, _)| to == session)
            .map(|(_, _, m)| m.clone())
            .collect()
    }
    fn free(&self, session: &str) {
        self.terminals.busy.lock().remove(session);
        self.service.feed.flush_instructions(session).unwrap();
    }
}
fn code(result: MethodResult) -> String {
    result.unwrap_err().code
}

#[test]
fn a_busy_orc_answers_a_relayed_message_after_a_broker_restart() {
    let mut w = World::new();
    w.terminals.busy.lock().insert(B.into());
    let id = w.open(A, &[B], "answered");
    w.pass();
    assert!(w.typed(B).is_empty());
    let view = w.view(A, &id);
    assert_eq!(view["deliveries"][0]["state"], "waiting");
    assert_eq!(view["deliveries"][0]["heldBy"], "composer-occupied");
    assert_eq!(view["waitingOn"][0]["name"], "Beta");

    w.restart();
    w.pass();
    w.free(B);
    w.settle();
    let got = w.typed(B);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].contains("Alpha needs your answer (ask 0):\nWhich branch has the parser?"));
    assert!(got[0].contains("not the operator"));
    let done = w
        .post(B, &id, "1", json!({"act":"answer","text":"parser-v2"}))
        .unwrap();
    assert_eq!(done["outcome"]["outcome"], "acknowledged");
    w.settle();
    let got = w.typed(A);
    assert_eq!(got.len(), 1);
    assert!(
        got[0].contains("Beta answered (ask 0):\nparser-v2"),
        "{}",
        got[0]
    );
    assert!(
        w.service.store.lock().live().unwrap().is_empty(),
        "nothing left to watch"
    );
    assert!(!w.service.pass());
}

#[test]
fn a_replacement_strigoi_is_told_what_its_predecessor_owed_and_answers() {
    // Once for a question the predecessor had read, once for one it never saw.
    for read in [true, false] {
        let mut w = World::new();
        if !read {
            w.terminals.busy.lock().insert(S1.into());
        }
        let id = w.open(A, &["strigoi"], "answered");
        w.settle();
        assert_eq!(w.typed(S1).len(), usize::from(read));
        w.renew();
        w.settle();
        w.service
            .feed
            .flush_instructions("resident:strigoi")
            .unwrap();
        w.settle();
        let got = w.typed(S2);
        assert_eq!(got.len(), 1, "read={read} {got:?}");
        assert!(got[0].contains("Which branch has the parser?"));
        // The old session lost its voice along with its seat.
        assert!(
            w.post(S1, &id, "1", json!({"act":"answer","text":"stale"}))
                .is_err()
        );
        let done = w
            .post(S2, &id, "1", json!({"act":"answer","text":"main"}))
            .unwrap();
        assert_eq!(done["outcome"]["outcome"], "acknowledged");
        w.settle();
        assert_eq!(w.typed(A).len(), 1);
        assert_eq!(w.typed(S2).len(), 1);
    }
}

#[test]
fn a_pair_settles_a_problem_without_anyone_else() {
    let w = World::new();
    let id = w.open(A, &[B], "agreed");
    w.settle();
    w.post(
        B,
        &id,
        "1",
        json!({"act":"propose","text":"Split the file"}),
    )
    .unwrap();
    w.settle();
    assert!(w.typed(A)[0].contains("Beta proposes revision 1"));
    w.post(
        A,
        &id,
        "1",
        json!({"act":"object","revision":1,"text":"It has one caller"}),
    )
    .unwrap();
    w.settle();
    assert!(w.typed(B)[1].contains("Alpha objects: It has one caller"));
    w.post(B, &id, "2", json!({"act":"propose","text":"Leave it"}))
        .unwrap();
    // An acceptance of the text that was replaced does not count.
    assert_eq!(
        code(w.post(A, &id, "2", json!({"act":"accept","revision":1}))),
        "MATTER_REVISION_STALE"
    );
    let done = w
        .post(A, &id, "3", json!({"act":"accept","revision":2}))
        .unwrap();
    assert_eq!(done["outcome"], json!({"outcome":"agreed","revision":2}));
    w.settle();
    assert!(
        w.typed(B)
            .last()
            .unwrap()
            .contains("agreed on revision 2:\nLeave it")
    );
}

#[test]
fn a_dead_participant_is_reported_and_a_brief_absence_is_not() {
    let w = World::new();
    let id = w.open(A, &[B], "answered");
    w.settle();
    w.exit(B, "Beta");
    w.pass();
    w.later(GRACE_MS - 1);
    w.pass();
    assert_eq!(
        w.view(A, &id)["state"],
        "open",
        "still within the grace period"
    );
    w.later(1);
    w.settle();
    let view = w.view(A, &id);
    assert_eq!(
        view["outcome"],
        json!({"outcome":"lapsed","cause":"seat-lost","spread":[]})
    );
    assert!(w.typed(A)[0].contains("A participant's session ended"));
    // Addressing a dead session at all fails at once.
    let again = json!({"actorSessionId":A,"requestId":"r2","to":[B],"subject":"s","text":"t","closesWhen":"answered"});
    assert_eq!(
        code(w.call("open", &again)),
        "MATTER_PARTICIPANT_UNAVAILABLE"
    );
}

#[test]
fn silence_gets_one_reminder_and_then_ends_at_the_deadline() {
    let w = World::new();
    let id = w.open(A, &[B], "agreed");
    w.settle();
    w.later(2 * 3_600_000);
    w.settle();
    w.settle();
    let got = w.typed(B);
    assert_eq!(got.len(), 2);
    assert!(got[1].contains("Reminder, half the time is gone. Alpha needs your answer"));
    w.later(2 * 3_600_000);
    // Too late even if the timer has not run yet.
    assert_eq!(
        code(w.post(B, &id, "1", json!({"act":"say","text":"hi"}))),
        "MATTER_OVERDUE"
    );
    w.settle();
    assert_eq!(w.view(B, &id)["outcome"]["cause"], "deadline");
    assert_eq!(w.typed(A).len(), 1);
}

#[test]
fn a_question_that_stopped_mattering_is_withdrawn_from_the_queue() {
    let w = World::new();
    w.terminals.busy.lock().insert(B.into());
    let id = w.open(A, &[B], "answered");
    w.pass();
    w.post(A, &id, "1", json!({"act":"withdraw","text":"Found it"}))
        .unwrap();
    w.pass();
    w.free(B);
    w.settle();
    let got = w.typed(B);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].contains("Withdrawn by Alpha: Found it"));
    let ended: Vec<_> = w
        .service
        .thread(&id)
        .unwrap()
        .deliveries
        .iter()
        .map(|d| d.ended)
        .collect();
    assert_eq!(ended, [Some(Ended::Cancelled), Some(Ended::Reached)]);
}

#[test]
fn a_question_that_stopped_mattering_during_a_crash_is_never_typed() {
    // Died after planning the message, then after queueing it unrecorded.
    for (boundary, busy) in [(1, false), (2, true)] {
        let mut w = World::new();
        let id = w.open(A, &[B], "answered");
        if busy {
            w.terminals.busy.lock().insert(B.into());
        }
        w.service.store.lock().crash_in = Some(boundary);
        w.pass();
        assert_eq!(w.service.store.lock().crash_in, Some(0));
        assert_eq!(w.service.feed.mailbox(B).unwrap().len(), usize::from(busy));
        w.restart();
        w.post(A, &id, "1", json!({"act":"withdraw","text":"Found it"}))
            .unwrap();
        w.pass();
        w.free(B);
        w.settle();
        let got = w.typed(B);
        assert_eq!(got.len(), 1, "boundary {boundary}: {got:?}");
        assert!(got[0].contains("Withdrawn by Alpha: Found it"));
        assert!(w.service.store.lock().live().unwrap().is_empty());
    }
}

#[test]
fn a_decision_made_long_after_a_split_still_reaches_everyone() {
    let mut w = World::new();
    let id = w.open(A, &[B, C], "agreed");
    w.settle();
    w.post(B, &id, "1", json!({"act":"propose","text":"Rewrite"}))
        .unwrap();
    w.post(
        C,
        &id,
        "1",
        json!({"act":"object","revision":1,"text":"Too risky"}),
    )
    .unwrap();
    w.later(4 * 3_600_000);
    w.settle();
    w.later(4 * 3_600_000);
    w.settle();
    assert!(
        w.service.store.lock().live().unwrap().is_empty(),
        "the reminder was the last thing time could add"
    );
    w.post(A, &id, "9", json!({"act":"settle","text":"Keep it"}))
        .unwrap();
    w.restart();
    w.settle();
    for seat in [B, C] {
        assert!(
            w.typed(seat)
                .pop()
                .unwrap()
                .contains("Alpha settled the split:\nKeep it")
        );
    }
    assert!(w.service.store.lock().live().unwrap().is_empty());
}

#[test]
fn a_split_goes_back_to_whoever_opened_it() {
    let w = World::new();
    let id = w.open(A, &[B, C], "agreed");
    w.settle();
    w.post(B, &id, "1", json!({"act":"propose","text":"Rewrite"}))
        .unwrap();
    w.post(
        C,
        &id,
        "1",
        json!({"act":"object","revision":1,"text":"Too risky"}),
    )
    .unwrap();
    w.later(4 * 3_600_000);
    w.settle();
    let got = w.typed(A).pop().unwrap();
    assert!(
        got.contains("Gamma objects: Too risky") && got.contains("Alpha took no position"),
        "{got}"
    );
    assert!(got.contains("take it to the operator"));
    assert_eq!(
        code(w.post(B, &id, "9", json!({"act":"settle","text":"Mine"}))),
        "MATTER_OPENER_ONLY"
    );
    w.post(A, &id, "9", json!({"act":"settle","text":"Keep it"}))
        .unwrap();
    w.settle();
    assert!(
        w.typed(B)
            .pop()
            .unwrap()
            .contains("Alpha settled the split:\nKeep it")
    );
}

#[test]
fn strigoi_can_be_written_to_between_sessions_but_not_while_switched_off() {
    let mut w = World::before_strigoi_starts();
    let desired = |to: &str| World::resident(w.dir.path(), |s| s["desired"] = json!(to));
    desired("disabled");
    let off = json!({"actorSessionId":A,"requestId":"off","to":["strigoi"],"subject":"s","text":"t","closesWhen":"answered"});
    assert_eq!(code(w.call("open", &off)), "MATTER_PARTICIPANT_UNAVAILABLE");
    desired("enabled");
    let id = w.open(A, &["strigoi"], "answered");
    assert_eq!(w.view(A, &id)["seats"][1]["state"], "away");
    w.pass();
    assert!(w.typed(S1).is_empty());
    w.strigoi_starts();
    w.pass();
    assert_eq!(w.typed(S1).len(), 1);
    assert_eq!(w.view(A, &id)["seats"][1]["state"], "running");
}

#[test]
fn orcs_with_the_same_title_can_be_told_apart() {
    let w = World::new();
    World::session(w.dir.path(), B, "Alpha", "active");
    let rows = crate::store::SessionStore::new(w.dir.path())
        .load()
        .unwrap();
    let row = rows.iter().find(|r| r["id"] == B).unwrap();
    w.service.shared.committed_record(B, Some(row));
    let id = w.open(A, &[B, C], "answered");
    let names: Vec<_> = w.view(A, &id)["seats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].clone())
        .collect();
    assert_eq!(names, ["Alpha, seat 0", "Alpha, seat 1", "Gamma"]);
}

#[test]
fn identity_and_scope_come_from_the_binding_and_never_from_the_request() {
    let w = World::new();
    let id = w.open(A, &[B], "answered");
    // A third Orc cannot see or join it, and learns nothing about it.
    assert_eq!(
        code(w.call("read", &json!({"actorSessionId":C,"matterId":id}))),
        "MATTER_NOT_FOUND"
    );
    assert_eq!(
        code(w.post(C, &id, "1", json!({"act":"answer","text":"me"}))),
        "MATTER_NOT_FOUND"
    );
    assert_eq!(
        code(w.post(A, &id, "1", json!({"act":"answer","text":"me"}))),
        "MATTER_REPLY_NOT_OWED"
    );
    let stranger = "d0000000-0000-4000-8000-00000000000d";
    assert_eq!(
        code(w.call("read", &json!({"actorSessionId":stranger}))),
        "ACTOR_NOT_AUTHORIZED"
    );
    let open = |to: &str, by: &str| {
        w.call("open", &json!({"actorSessionId":by,"requestId":"x","to":[to],"subject":"s","text":"t","closesWhen":"answered"}))
    };
    assert_eq!(code(open(stranger, A)), "MATTER_PARTICIPANT_UNKNOWN");
    assert_eq!(code(open(A, A)), "INVALID_REQUEST");
    // Without the existing workflow grant there is nobody to address.
    let mut narrow = binding(&key(C), C);
    narrow["grant"]["capabilities"] = json!(["thread.read"]);
    append(w.dir.path(), "orchestration/bindings.jsonl", &narrow);
    assert_eq!(code(open(B, C)), "CAPABILITY_DENIED");
}

#[test]
fn retries_are_free_and_reused_ids_are_refused() {
    let w = World::new();
    let id = w.open(A, &[B], "agreed");
    assert_eq!(w.open(A, &[B], "agreed"), id);
    let other = json!({"actorSessionId":A,"requestId":"r","to":[C],"subject":"s","text":"t","closesWhen":"agreed"});
    assert_eq!(code(w.call("open", &other)), "MATTER_REQUEST_ID_REUSED");
    for _ in 0..3 {
        w.post(B, &id, "1", json!({"act":"say","text":"Looking"}))
            .unwrap();
        // The same short ID from the other seat is a different act.
        w.post(A, &id, "1", json!({"act":"say","text":"Thanks"}))
            .unwrap();
    }
    assert_eq!(w.view(A, &id)["log"].as_array().unwrap().len(), 3);
    assert_eq!(
        code(w.post(B, &id, "1", json!({"act":"say","text":"Else"}))),
        "MATTER_ACT_ID_REUSED"
    );
}

#[test]
fn contradictory_requests_are_refused_instead_of_partly_obeyed() {
    let w = World::new();
    let id = w.open(A, &[B], "agreed");
    for bad in [
        json!({"act":"accept","revision":1,"text":"if you rename it"}),
        json!({"act":"say","text":"x","revision":1}),
        json!({"act":"object","text":"no revision"}),
        json!({"act":"say"}),
        json!({"act":"say","text":"  "}),
        json!({"act":"approve","text":"x"}),
        json!({"act":"say","text":"x","extra":1}),
    ] {
        assert_eq!(
            code(w.post(B, &id, "1", bad.clone())),
            "INVALID_REQUEST",
            "{bad}"
        );
    }
}

#[test]
fn a_runaway_conversation_is_bounded() {
    let w = World::new();
    let open = |n: u32| {
        w.call(
            "open",
            &json!({"actorSessionId":A,"requestId":n.to_string(),"to":[B],"subject":"s","text":"t",
            "closesWhen":"answered","maxActs":4}),
        )
    };
    for n in 0..MAX_OPEN {
        open(n).unwrap();
    }
    assert_eq!(code(open(MAX_OPEN)), "MATTER_LIMIT");
    let id = str(&open(0).unwrap()["matterId"]).to_owned();
    for n in 0..3 {
        w.post(A, &id, &n.to_string(), json!({"act":"say","text":"x"}))
            .unwrap();
    }
    assert_eq!(w.view(A, &id)["outcome"]["cause"], "act-limit");
    open(MAX_OPEN).unwrap();
}

#[test]
fn the_file_is_private_and_appears_only_with_the_first_matter() {
    let w = World::new();
    let path = w.dir.path().join("orchestration/matters");
    assert_eq!(
        w.call("read", &json!({"actorSessionId":A})).unwrap(),
        json!({"matters":[]})
    );
    assert!(!w.service.pass() && !path.exists());
    w.open(A, &[B], "answered");
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o700);
    for file in fs::read_dir(&path).unwrap() {
        assert_eq!(mode(&file.unwrap().path()), 0o600);
    }
}

#[test]
fn one_damaged_matter_is_reported_and_does_not_stop_the_others() {
    let mut w = World::new();
    let bad = w.open(A, &[B], "answered");
    let db =
        rusqlite::Connection::open(w.dir.path().join("orchestration/matters/matters-v1.sqlite"))
            .unwrap();
    db.execute(
        "UPDATE events SET body = replace(body, 'Which', 'x\"') WHERE matter = ?1",
        [&bad],
    )
    .unwrap();
    drop(db);
    w.restart();
    // Opened later, so every pass reaches the damaged one first.
    w.later(1);
    let good = w.call("open", &json!({"actorSessionId":A,"requestId":"2","to":[C],"subject":"s","text":"t","closesWhen":"answered"})).unwrap();
    w.settle();
    assert_eq!(w.typed(C).len(), 1);
    assert!(w.typed(B).is_empty());
    assert_eq!(
        code(w.call("read", &json!({"actorSessionId":A,"matterId":bad}))),
        "MATTER_CORRUPT"
    );
    let list = w.call("read", &json!({"actorSessionId":A})).unwrap();
    let states: Vec<_> = list["matters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["matterId"] == good["matterId"], m.get("error").is_some()))
        .collect();
    assert!(
        states.contains(&(true, false)) && states.contains(&(false, true)),
        "{list}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_registered_service_delivers_by_itself_and_stops_cleanly() {
    let w = World::new();
    let registry = MethodRegistry::for_state_mode(
        &AppPaths {
            broker_socket_path: w.dir.path().join("unused.sock"),
            app_state_directory: w.dir.path().into(),
        },
        None,
        true,
    )
    .unwrap();
    let service = registry.matters.clone().unwrap();
    start(&service, &tokio::runtime::Handle::current());
    let open = json!({"actorSessionId":A,"requestId":"r","to":[B],"subject":"s","text":"t","closesWhen":"answered"});
    let (s, raw) = (service.clone(), open.to_string());
    let view = writers::spawn(move || s.call("agent.matter.open", &raw))
        .await
        .unwrap()
        .unwrap();
    let id = str(&view["matterId"]).to_owned();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while service.thread(&id).unwrap().deliveries.is_empty() {
        assert!(std::time::Instant::now() < end, "nothing was sent");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let s = service.clone();
    writers::spawn(move || s.stop()).await.unwrap();
    assert!(!service.pass(), "a stopped service sends nothing");
}
