use super::*;
use crate::methods::{control::wave_tests::*, notify::Feed};

mod continuation;

fn replay(input: &str) {
    replay_from(input, 117)
}
/// `control_ids` is the first id the control allocates: the TS generator numbers every call from
/// 100, so it starts later only when earlier calls (submits) consumed ids first.
fn replay_from(input: &str, control_ids: u32) {
    let tmp = tempfile::tempdir().unwrap();
    let f = seed(tmp.path(), input);
    crate::store::strigoi::NEXT_WRITER_ENV.set(Some(Arc::new(Fixed(103))));
    let feed = Arc::new(Feed::with_ports(
        tmp.path(),
        Arc::new(Fixed(100)),
        Arc::new(Fixed(0)),
    ));
    let shared = Shared::new(Arc::new(ReadContext {
        state_dir: tmp.path().into(),
    }));
    assert!(shared.coordination.feed.set(Arc::downgrade(&feed)).is_ok());
    let control = Arc::new(Control::from_shared(
        shared,
        Arc::new(Fixed(control_ids)),
        Arc::new(Fixed(0)),
        feed.admission.clone(),
    ));
    assert!(feed.resident.set(Arc::downgrade(&control)).is_ok());
    for c in array(&f["calls"]) {
        check(c, control.execute(text(&c["method"]), &c["params"]));
    }
    check_tree(tmp.path(), &f);
}
#[test]
fn configure_wire_and_durable_selection() {
    replay(include_str!(
        "../../../tests/oracles/rt-jobs/configure.json"
    ));
}
#[test]
fn reconfigure_while_active_changes_only_model_and_effort() {
    replay_from(
        include_str!("../../../tests/oracles/rt-jobs/reconfigure.json"),
        100,
    );
}
#[test]
fn resident_wire_and_durable_instruction_and_legacy_receipt() {
    replay(include_str!("../../../tests/oracles/rt-jobs/resident.json"));
}

use parking_lot::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
struct Clock(AtomicU32);
impl Environment for Clock {
    fn now(&self) -> String {
        "2026-12-15T00:00:00.123Z".into()
    }
    fn uuid(&self) -> String {
        format!(
            "10000000-0000-4000-8000-{:012}",
            self.0.fetch_add(1, Ordering::Relaxed)
        )
    }
}
struct Registry {
    mode: &'static str,
    path: std::path::PathBuf,
    row: Mutex<Option<Value>>,
    prompt: Mutex<String>,
    checks: AtomicU32,
    starts: AtomicU32,
    recoveries: AtomicU32,
}
const PRIOR: &str = "10000000-0000-4000-8000-000000000001";
impl Registry {
    fn renewal(&self) -> bool {
        matches!(self.mode, "renew" | "changed")
    }
}
impl Runtime for Registry {
    fn sessions(&self) -> Option<&dyn SessionStarter> {
        Some(self)
    }
    fn alfred_skill_path(&self) -> std::path::PathBuf {
        self.path.clone()
    }
    fn owns(&self, id: &str) -> bool {
        matches!(
            self.mode,
            "owned" | "manual-adoption" | "modal" | "renew" | "changed" | "checkpoint"
        ) && self.row.lock().as_ref().is_some_and(|r| r["id"] == id)
    }
}
impl SessionStarter for Registry {
    fn get(&self, id: &str) -> Result<Option<Value>> {
        if self.renewal() && id == PRIOR {
            return Ok(Some(json!({"id":id,"generation":3,"exitCode":0})));
        }
        Ok(self.row.lock().clone().filter(|r| r["id"] == id))
    }
    fn launch_outcome(&self, reservation: &LaunchReservation, generation: u64) -> LaunchOutcome {
        let r = self.get(&reservation.session_id).unwrap().unwrap();
        assert_eq!(r["generation"], generation);
        assert_eq!(
            reservation.transition_id,
            if self.renewal() {
                "10000000-0000-4000-8000-000000000100"
            } else {
                "10000000-0000-4000-8000-000000000101"
            }
        );
        match self.mode {
            "changed" if self.checks.fetch_add(1, Ordering::Relaxed) > 0 => {
                LaunchOutcome::Unresolved
            }
            "unresolved" => LaunchOutcome::Unresolved,
            "failed" => LaunchOutcome::Failed(crate::runtime::contract::RegistryError::new(
                "INVALID_SELECTION",
                "bad selection",
            )),
            _ => LaunchOutcome::Owned(r),
        }
    }
    fn modal_open(&self, _: &Value) -> Result<bool> {
        Ok(self.mode == "modal"
            || self
                .row
                .lock()
                .as_ref()
                .is_some_and(|r| r["fixtureModal"] == true))
    }
    fn retired(&self, who: &Value) -> Result<bool> {
        Ok(self.renewal() && who["sessionId"] == PRIOR && who["generation"] == 3)
    }
    fn foreground_activity(&self, _: &Value, _: Option<&Value>) -> Option<Value> {
        self.row.lock().as_ref()?.get("fixtureActivity").cloned()
    }
    fn boundary(&self, _: &Value) -> Result<Boundary> {
        if self
            .row
            .lock()
            .as_ref()
            .is_some_and(|r| r["attachmentState"] == "controlled")
        {
            return Ok(Boundary::Busy);
        }
        Ok(Boundary::Safe)
    }
    fn prepare_resident(&self, _: &Value) -> MethodResult {
        Ok(json!({"providerInstructions":"system"}))
    }
    fn start(
        &self,
        request: Value,
        reservation: LaunchReservation,
        record: &dyn Fn(u64) -> Result<()>,
        activate: &Activation<'_>,
    ) -> Result<()> {
        assert_eq!(self.starts.fetch_add(1, Ordering::Relaxed), 0);
        *self.prompt.lock() = text(&request["providerInstructions"]).into();
        record(7)?;
        activate(&mut || {
            *self.row.lock() = Some(
                json!({"id":reservation.session_id,"provider":"codex","cwd":"/work","sandbox":"read-only","generation":7,"executionState":"active","exitCode":null}),
            );
            Ok(())
        })
    }
    fn stop(&self, _: &Value) -> Result<()> {
        panic!("unexpected stop")
    }
    fn observe(&self, binding: &Value, r: &Value) -> Result<()> {
        assert_eq!(binding["sessionId"], r["id"]);
        Ok(())
    }
    fn submit(
        &self,
        who: &Value,
        id: &str,
        prompt: String,
        activate: &Activation<'_>,
    ) -> Result<bool> {
        if self.mode == "manual-adoption" {
            assert!(self.owns(text(&who["sessionId"])));
            assert!(!id.is_empty());
            if self
                .row
                .lock()
                .as_ref()
                .is_some_and(|r| r["fixtureTakeControl"] == true)
            {
                self.row.lock().as_mut().unwrap()["attachmentState"] = "controlled".into();
            }
            if self
                .row
                .lock()
                .as_ref()
                .is_some_and(|r| r["fixtureRefused"] == true)
            {
                return Ok(false);
            }
        } else {
            assert_eq!(self.mode, "checkpoint");
            assert_eq!(who["sessionId"], PRIOR);
            assert_eq!(id, "10000000-0000-4000-8000-000000000101");
        }
        activate(&mut || {
            assert_eq!(self.checks.fetch_add(1, Ordering::Relaxed), 0);
            *self.prompt.lock() = prompt.clone();
            Ok(())
        })?;
        if self
            .row
            .lock()
            .as_ref()
            .is_some_and(|r| r["fixtureUncertain"] == true)
        {
            return Err(internal("Lost render receipt"));
        }
        Ok(true)
    }
    fn recover_workers(
        &self,
        _: &Control,
        _: &Value,
        rows: &[Value],
        validate: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<Value>> {
        validate()?;
        assert!(rows.is_empty());
        assert_eq!(self.recoveries.fetch_add(1, Ordering::Relaxed), 0);
        Ok(vec![])
    }
    fn subscribe(&self, _: Arc<dyn Fn(&str) + Send + Sync>) -> Box<dyn FnOnce() + Send> {
        Box::new(|| {})
    }
}
#[test]
fn passive_and_successor_launch_wire_and_durable_reservations() {
    for (mode, input) in [
        (
            "owned",
            include_str!("../../../tests/oracles/rt-jobs/launch-owned.json"),
        ),
        (
            "modal",
            include_str!("../../../tests/oracles/rt-jobs/launch-modal.json"),
        ),
        (
            "unresolved",
            include_str!("../../../tests/oracles/rt-jobs/launch-unresolved.json"),
        ),
        (
            "failed",
            include_str!("../../../tests/oracles/rt-jobs/launch-failed.json"),
        ),
        (
            "renew",
            include_str!("../../../tests/oracles/rt-jobs/launch-renew.json"),
        ),
        (
            "changed",
            include_str!("../../../tests/oracles/rt-jobs/launch-changed.json"),
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let f = seed(tmp.path(), input);
        let port = Arc::new(Registry {
            mode,
            path: tmp.path().join("absent.md"),
            row: Mutex::default(),
            prompt: Mutex::default(),
            checks: AtomicU32::new(0),
            starts: AtomicU32::new(0),
            recoveries: AtomicU32::new(0),
        });
        let feed = Arc::new(Feed::open(tmp.path()));
        let service = Arc::new(Control::new(
            tmp.path(),
            Arc::new(Clock(AtomicU32::new(100))),
            port.clone(),
        ));
        assert!(
            service
                .shared
                .coordination
                .feed
                .set(Arc::downgrade(&feed))
                .is_ok()
        );
        service.start();
        if mode != "changed" {
            service.wake();
        }
        assert_eq!(port.starts.load(Ordering::Relaxed), 1);
        assert_eq!(*port.prompt.lock(), text(&f["prompt"]));
        assert_eq!(
            jsjson::stringify(&service.inspect().unwrap()).unwrap(),
            jsjson::stringify(&f["inspection"]).unwrap(),
            "{mode}"
        );
        check_tree(tmp.path(), &f);
        service.dispose();
    }
}

fn adoption_fixture(tmp: &tempfile::TempDir) -> (Value, Arc<Control>, Arc<Registry>, Arc<Feed>) {
    adoption_fixture_with_mode(tmp, "owned")
}

fn adoption_fixture_with_mode(
    tmp: &tempfile::TempDir,
    mode: &'static str,
) -> (Value, Arc<Control>, Arc<Registry>, Arc<Feed>) {
    let f = seed(
        tmp.path(),
        include_str!("../../../tests/oracles/rt-jobs/adopt.json"),
    );
    let session =
        jsjson::parse(&std::fs::read_to_string(tmp.path().join("sessions/catalog.jsonl")).unwrap())
            .unwrap();
    let port = Arc::new(Registry {
        mode,
        path: tmp.path().join("absent.md"),
        row: Mutex::new(Some(session["record"].clone())),
        prompt: Mutex::default(),
        checks: AtomicU32::new(0),
        starts: AtomicU32::new(0),
        recoveries: AtomicU32::new(0),
    });
    let feed = Arc::new(Feed::open(tmp.path()));
    let shared = Shared::new(Arc::new(ReadContext {
        state_dir: tmp.path().into(),
    }));
    assert!(shared.coordination.feed.set(Arc::downgrade(&feed)).is_ok());
    let service = Arc::new(Control::from_shared(
        shared,
        Arc::new(Clock(AtomicU32::new(100))),
        port.clone(),
        feed.admission.clone(),
    ));
    assert!(feed.resident.set(Arc::downgrade(&service)).is_ok());
    (f, service, port, feed)
}

#[test]
fn native_adoption_wire_and_durable_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let (f, service, port, _feed) = adoption_fixture(&tmp);
    service.start();
    service.wake();
    let inspected = service.inspect().unwrap();
    assert_eq!(
        inspected["readiness"], "ready",
        "{}",
        inspected["state"]["hold"]
    );
    assert_eq!(port.starts.load(Ordering::Relaxed), 0);
    assert_eq!(port.recoveries.load(Ordering::Relaxed), 1);
    let active = service.read().unwrap();
    assert!(
        service
            .admission
            .acquire(&active, &identity(&active))
            .is_ok()
    );
    assert_eq!(
        jsjson::stringify(&inspected).unwrap(),
        jsjson::stringify(&f["inspection"]).unwrap()
    );
    check_tree(tmp.path(), &f);
    service.dispose();
}

#[test]
fn runtime_recovery_rechecks_demand_without_unlocking_a_manual_receipt() {
    for (deferred, resume) in [(true, true), (true, false), (false, false)] {
        assert_recovery_submission(deferred, resume);
    }
}

fn assert_recovery_submission(deferred: bool, resume: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let (_, service, port, _feed) = adoption_fixture_with_mode(&tmp, "manual-adoption");
    // The operator revived the bound successor, reviewed the packet directly
    // and acknowledged it without an automatically submitted adoption turn.
    let mut before = service.read().unwrap();
    let transition = &mut before["transition"];
    remove(transition, "adoptionTurn");
    transition["adoptionDeferred"] = true.into();
    transition["reason"] = "runtime-recovery".into();
    transition["recovery"] = true.into();
    let packet = transition["packet"].clone();
    let who = identity(&before);
    service.commit_phase(before, true).unwrap();
    let ack = json!({
        "actorSessionId":who["sessionId"],"mutationId":"fixture-manual-ack",
        "packetHash":packet["sha256"],"coverageId":packet["coverageId"],
        "handledSourceIds":[],"account":"Reviewed the fixture packet only"
    });
    service.start();
    assert_eq!(service.inspect().unwrap()["readiness"], "passive");
    service.execute("agent.strigoi.acknowledge", &ack).unwrap();
    assert_eq!(service.inspect().unwrap()["readiness"], "held");
    assert_eq!(port.checks.load(Ordering::Relaxed), 0);
    if !deferred {
        let mut stored = service.read().unwrap();
        remove(&mut stored["transition"], "adoptionDeferred");
        service.commit_phase(stored, true).unwrap();
    }
    service
        .execute(
            "strigoi.submit",
            &json!({"message":"Check the fixture status"}),
        )
        .unwrap();
    if resume {
        service
            .execute("strigoi.resume", &json!({"mutationId":"fixture-resume"}))
            .unwrap();
    }
    service.wake();
    let status = service.inspect().unwrap();
    assert_eq!(status["adoption"], "acknowledged");
    assert_eq!(status["state"]["transition"]["packet"], packet);
    assert_eq!(identity(&status["state"]), who);
    let receipts = array(&status["state"]["continuityReceipts"]);
    assert_eq!(
        receipts
            .iter()
            .filter(|r| r["mutationId"] == ack["mutationId"])
            .count(),
        1
    );
    assert_eq!(
        port.checks.load(Ordering::Relaxed),
        1,
        "phase={}, turn={}, deferred={}, hold={}",
        status["state"]["transition"]["phase"],
        status["state"]["transition"]["adoptionTurn"],
        status["state"]["transition"]["adoptionDeferred"],
        status["state"]["hold"]
    );
    assert_eq!(status["readiness"], "held");
    assert!(
        service
            .admission
            .acquire(&service.read().unwrap(), &who)
            .is_err()
    );
    service.wake();
    assert_eq!(port.checks.load(Ordering::Relaxed), 1);
    assert_eq!(port.starts.load(Ordering::Relaxed), 0);
    assert_eq!(port.recoveries.load(Ordering::Relaxed), 0);
    service.dispose();
}

#[test]
fn controlled_recovery_requires_matching_foreground_completion_and_reconciles_once() {
    exercise_foreground_recovery(false, "controlled");
}

#[test]
fn legacy_acknowledgement_is_never_recast_as_foreground_proof_on_retry() {
    exercise_foreground_recovery(true, "controlled");
}

#[test]
fn detached_recovery_correlates_a_real_turn_while_the_terminal_is_closed() {
    exercise_foreground_recovery(true, "detached");
}

#[test]
fn releasing_control_after_ack_does_not_orphan_the_native_turn() {
    exercise_foreground_recovery(false, "release");
}

#[test]
fn aborted_foreground_needs_fresh_adoption() {
    exercise_foreground_recovery(false, "cancelled");
}

fn exercise_foreground_recovery(legacy: bool, attachment: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let (_, service, port, _feed) = adoption_fixture_with_mode(&tmp, "manual-adoption");
    let mut before = service.read().unwrap();
    let transition = &mut before["transition"];
    remove(transition, "adoptionTurn");
    remove(transition, "adoptionDeferred");
    transition["reason"] = "runtime-recovery".into();
    transition["recovery"] = true.into();
    let packet = transition["packet"].clone();
    let who = identity(&before);
    service.commit_phase(before, true).unwrap();
    let activity = |kind: &str, session: &str, turn: &str, time: &str| {
        let mut row = port.row.lock();
        let row = row.as_mut().unwrap();
        row["attachmentState"] = match (attachment, kind) {
            ("release" | "cancelled", "task_started") => "controlled",
            ("release" | "cancelled", _) => "detached",
            _ => attachment,
        }
        .into();
        row["fixtureActivity"] = json!({"kind":kind,"nativeSessionId":session,
            "providerTurnId":turn,"occurredAt":time});
    };
    activity(
        "task_started",
        "native-session",
        "interactive",
        "2026-12-15T00:00:00.100Z",
    );
    service.start();
    let ack = json!({"actorSessionId":who["sessionId"],"mutationId":"interactive-ack",
        "packetHash":packet["sha256"],"coverageId":packet["coverageId"],
        "handledSourceIds":[],"account":"Reviewed the checkpoint in this conversation"});
    if legacy {
        let mut prior = ack.clone();
        prior["mutationId"] = "legacy-ack".into();
        remove(port.row.lock().as_mut().unwrap(), "fixtureActivity");
        service
            .execute("agent.strigoi.acknowledge", &prior)
            .unwrap();
        activity(
            "task_started",
            "native-session",
            "interactive",
            "2026-12-15T00:00:00.100Z",
        );
        service
            .execute("agent.strigoi.acknowledge", &prior)
            .unwrap();
        let state = service.read().unwrap();
        assert!(state["transition"].get("foregroundAdoption").is_none());
        assert!(service.admission.acquire(&state, &who).is_err());
    }
    service.execute("agent.strigoi.acknowledge", &ack).unwrap();
    service.execute("agent.strigoi.acknowledge", &ack).unwrap();
    if attachment == "cancelled" {
        activity(
            "turn_aborted",
            "native-session",
            "interactive",
            "2026-12-15T00:00:00.124Z",
        );
        service.wake();
        service.execute("agent.strigoi.acknowledge", &ack).unwrap();
        let state = service.read().unwrap();
        assert!(state["transition"].get("foregroundAdoption").is_none());
        assert!(
            array(&state["continuityReceipts"])
                .iter()
                .any(|r| r["mutationId"] == "interactive-ack")
        );
        assert!(service.admission.acquire(&state, &who).is_err());
        assert_eq!(port.checks.load(Ordering::Relaxed), 0);
    }
    // A real 501 submission wakes a passive recovery. Re-reading this
    // logical inbox ID must not retype either recovery or the operator brief.
    let msg = json!({"messageId":"10000000-0000-4000-8000-000000000650","message":"[501 relay] receipt only"});
    let first = service.execute("strigoi.submit", &msg).unwrap();
    let again = service.execute("strigoi.submit", &msg).unwrap();
    assert_eq!(first["id"], again["id"]);
    assert_eq!(first["messageId"], msg["messageId"]);
    assert!(service.needs_adoption(&service.read().unwrap()).unwrap());
    if attachment == "cancelled" {
        service.wake();
        assert_eq!(port.checks.load(Ordering::Relaxed), 1);
        assert_eq!(port.recoveries.load(Ordering::Relaxed), 0);
        assert!(
            service
                .admission
                .acquire(&service.read().unwrap(), &who)
                .is_err()
        );
        service.dispose();
        return;
    }
    let checkpoint = json!({"actorSessionId":who["sessionId"],
        "mutationId":"foreground-checkpoint","prose":"Follow up on the pending 501 message."});
    assert_eq!(
        service
            .execute("agent.strigoi.checkpoint", &checkpoint)
            .unwrap_err()
            .code,
        "STRIGOI_FROZEN"
    );
    service.wake();
    assert!(
        service
            .admission
            .acquire(&service.read().unwrap(), &who)
            .is_err()
    );
    for (kind, sid, tid, at) in [
        (
            "task_complete",
            "other",
            "interactive",
            "2026-12-15T00:00:00.124Z",
        ),
        (
            "task_complete",
            "native-session",
            "different",
            "2026-12-15T00:00:00.124Z",
        ),
        (
            "task_complete",
            "native-session",
            "interactive",
            "2026-12-15T00:00:00.101Z",
        ),
        (
            "turn_aborted",
            "native-session",
            "different",
            "2026-12-15T00:00:00.124Z",
        ),
    ] {
        activity(kind, sid, tid, at);
        service.wake();
        assert_eq!(service.inspect().unwrap()["readiness"], "held");
        assert_eq!(port.recoveries.load(Ordering::Relaxed), 0);
    }
    activity(
        "task_complete",
        "native-session",
        "interactive",
        "2026-12-15T00:00:00.125Z",
    );
    port.row.lock().as_mut().unwrap()["fixtureModal"] = true.into();
    service.wake();
    assert_eq!(service.inspect().unwrap()["readiness"], "held");
    assert_eq!(port.recoveries.load(Ordering::Relaxed), 0);
    port.row.lock().as_mut().unwrap()["fixtureModal"] = false.into();
    service.wake();
    service.wake();
    let actual = service.inspect().unwrap();
    assert_eq!(actual["readiness"], "ready", "{}", actual["state"]["hold"]);
    assert_eq!(actual["state"]["transition"]["phase"], "complete");
    assert!(actual["state"]["transition"].get("adoptionTurn").is_none());
    assert_eq!(
        actual["state"]["transition"]["foregroundAdoption"]["receiptId"],
        "interactive-ack"
    );
    assert_eq!(port.checks.load(Ordering::Relaxed), 0);
    assert_eq!(port.recoveries.load(Ordering::Relaxed), 1);
    assert!(
        service
            .admission
            .acquire(&service.read().unwrap(), &who)
            .is_ok()
    );
    assert_eq!(
        array(&actual["state"]["continuityReceipts"])
            .iter()
            .filter(|r| r["mutationId"] == "interactive-ack")
            .count(),
        1
    );
    // The operator's real symptom was an acknowledged packet followed by a
    // frozen checkpoint. Exercise the same RPC after reconciliation.
    let saved = service
        .execute("agent.strigoi.checkpoint", &checkpoint)
        .unwrap();
    assert_eq!(
        service
            .execute("agent.strigoi.checkpoint", &checkpoint)
            .unwrap(),
        saved
    );
    assert_eq!(service.read().unwrap()["latestPacket"], saved);
    assert_ne!(saved["sha256"], packet["sha256"]);
    assert!(
        service
            .store
            .confirm_mutation("foreground-checkpoint")
            .is_ok()
    );
    assert_eq!(
        service.execute("strigoi.submit", &msg).unwrap()["id"],
        first["id"]
    );
    service.dispose();
}

#[test]
fn deferred_recovery_distinguishes_acknowledgement_from_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, service, port, _feed) = adoption_fixture(&tmp);
    // Model an owned successor that has not been asked to run a recovery turn.
    let mut before = service.read().unwrap();
    let transition = &mut before["transition"];
    remove(transition, "adoptionTurn");
    transition["reason"] = "runtime-recovery".into();
    transition["recovery"] = true.into();
    transition["adoptionDeferred"] = true.into();
    let packet = transition["packet"].clone();
    service.commit_phase(before, true).unwrap();
    service.start();
    let passive = service.inspect().unwrap();
    assert_eq!(passive["readiness"], "passive", "{passive}");
    let who = identity(&passive["state"]);
    let ack = json!({
        "actorSessionId":who["sessionId"],"mutationId":"fixture-ack",
        "packetHash":packet["sha256"],"coverageId":packet["coverageId"],
        "handledSourceIds":[],"account":"Reviewed the fixture packet"
    });
    service.execute("agent.strigoi.acknowledge", &ack).unwrap();
    let state = service.read().unwrap();
    assert!(!service.needs_adoption(&state).unwrap());
    assert!(service.admission.acquire(&state, &who).is_err());
    let status = service.inspect().unwrap();
    assert_eq!(status["adoption"], "acknowledged");
    assert_eq!(status["readiness"], "held");
    service
        .execute(
            "strigoi.submit",
            &json!({"message":"Check the fixture status"}),
        )
        .unwrap();
    assert!(service.needs_adoption(&service.read().unwrap()).unwrap());
    assert_eq!(port.starts.load(Ordering::Relaxed), 0);
    assert_eq!(port.recoveries.load(Ordering::Relaxed), 0);
    service.dispose();
}

#[test]
fn checkpoint_intent_without_receipt_never_retypes() {
    // The absolute prompt path itself is hashed in the intent archive. Create
    // this fixture exclusively. A pre-existing path must never be reused.
    let tmp = tempfile::Builder::new()
        .prefix("rt-jobs-checkpoint-73a5bd42")
        .rand_bytes(0)
        .tempdir_in("/tmp")
        .unwrap();
    let f = seed(
        tmp.path(),
        include_str!("../../../tests/oracles/rt-jobs/checkpoint.json"),
    );
    let session =
        jsjson::parse(&std::fs::read_to_string(tmp.path().join("sessions/catalog.jsonl")).unwrap())
            .unwrap();
    let port = Arc::new(Registry {
        mode: "checkpoint",
        path: tmp.path().join("absent.md"),
        row: Mutex::new(Some(session["record"].clone())),
        prompt: Mutex::default(),
        checks: AtomicU32::new(0),
        starts: AtomicU32::new(0),
        recoveries: AtomicU32::new(0),
    });
    let service = Arc::new(Control::new(
        tmp.path(),
        Arc::new(Clock(AtomicU32::new(100))),
        port.clone(),
    ));
    let transition = service
        .execute(
            "strigoi.renew",
            &json!({"expectedIncarnation":1,"mutationId":"renew"}),
        )
        .unwrap();
    assert_eq!(
        jsjson::stringify(&transition).unwrap(),
        jsjson::stringify(&f["transition"]).unwrap()
    );
    service.start();
    service.wake();
    assert_eq!(port.checks.load(Ordering::Relaxed), 1);
    assert_eq!(*port.prompt.lock(), text(&f["prompt"]));
    assert_eq!(
        jsjson::stringify(&service.inspect().unwrap()).unwrap(),
        jsjson::stringify(&f["inspection"]).unwrap()
    );
    check_tree(tmp.path(), &f);
    service.dispose();
}

#[test]
fn only_unambiguous_interrupted_recovery_links_carry_obligations() {
    let mut s = json!({"transition":{"id":"b","predecessor":{"sessionId":"second","generation":2},
        "reason":"runtime-recovery","recovery":true},
        "successionHistory":[{"id":"a","phase":"adopting","predecessor":{"sessionId":"first"},
        "successor":{"sessionId":"second","generation":2},"supersededBy":"b"}]});
    assert_eq!(
        recovery::lineage(&s).unwrap(),
        HashSet::from(["first", "second"])
    );
    for (field, invalid) in [
        ("phase", json!("complete")),
        ("id", json!("b")),
        ("successor", json!({"sessionId":"second","generation":3})),
    ] {
        let mut bad = s.clone();
        bad["successionHistory"][0][field] = invalid;
        assert_eq!(
            recovery::lineage(&bad).unwrap_err().message,
            "STRIGOI_INVALID_SUCCESSION_LINEAGE"
        );
    }
    let prior = s["successionHistory"][0].clone();
    append(&mut s, "successionHistory", prior);
    assert!(recovery::lineage(&s).is_err());
}
