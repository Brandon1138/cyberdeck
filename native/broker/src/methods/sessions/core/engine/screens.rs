use super::*;
use std::collections::VecDeque;

// Keep only the fallback payload for each debounced frame. A queued
// frame cannot be replaced with a later replay while the writer is busy.
struct Frozen {
    number: u64,
    revision: u64,
    text: String,
}
#[derive(Default)]
pub(super) struct Screens {
    armed: Option<(Instant, u64)>,
    running: bool,
    queue: VecDeque<Frozen>,
    overflow: bool,
}
impl Screens {
    fn next(&self, r: &RuntimeSession) -> u64 {
        self.queue
            .back()
            .map_or(r.completed_turns, |f| f.number.max(r.completed_turns))
            + 1
    }
    fn sync_hold(&self, r: &mut RuntimeSession) {
        r.gate.deferred = self.next(r) - u64::from(self.armed.is_none());
        if self.overflow && r.gate.commit_poisoned != Some(false) {
            r.gate.commit_poisoned = Some(true);
        }
    }
    pub(super) fn ready(&self) -> bool {
        !self.queue.is_empty()
    }
    fn freeze(&mut self, r: &mut RuntimeSession) {
        let Some((_, version)) = self.armed.take() else {
            return;
        };
        if version == r.revision
            && !r.composer.occupied
            && r.activity == AwaitingInput
            && r.gate.observed_working
        {
            let bytes = r.runtime().map(|h| h.snapshot()).unwrap_or_default();
            self.save(
                r,
                Adapter::fallback_terminal(&String::from_utf8_lossy(&bytes)),
            );
        }
        self.sync_hold(r);
    }
    fn save(&mut self, r: &mut RuntimeSession, text: String) {
        // Fail closed on pathological writer stalls. Never skip an ordinal
        // or silently attach newer text to one whose evidence was lost.
        if self.queue.len() >= 64
            || self.queue.iter().map(|f| f.text.len()).sum::<usize>() + text.len()
                > 16 * 1024 * 1024
        {
            self.overflow = true;
        } else {
            let number = self.next(r);
            r.reservation_floor = r.reservation_floor.max(number);
            self.queue.push_back(Frozen {
                number,
                revision: r.revision,
                text,
            });
        }
        r.gate.observed_working = false;
    }
    pub(super) fn current(
        &mut self,
        r: &mut RuntimeSession,
        terminal: bool,
    ) -> Option<(u64, Option<String>)> {
        if terminal
            || self
                .armed
                .is_some_and(|(deadline, _)| deadline <= Instant::now())
        {
            self.freeze(r);
        }
        if let Some(head) = self.queue.front() {
            if head.number != r.completed_turns + 1 {
                return None;
            }
            return Some((head.revision, Some(head.text.clone())));
        }
        self.armed.is_none().then_some((r.revision, None))
    }
    pub(super) fn reject_duplicate(&mut self, r: &mut RuntimeSession) {
        // Only positive, already-accounted evidence can release a reservation.
        // An unavailable or empty read must retain the exact original payload.
        self.queue.pop_front();
        for screen in &mut self.queue {
            screen.number -= 1;
        }
        r.reservation_floor = (self.next(r) - 1).max(r.gate.captured);
        self.sync_hold(r);
    }
    /// Release a turn that never ran. Returns whether one was being awaited.
    pub(super) fn unstarted(&mut self, r: &mut RuntimeSession) -> bool {
        let owed = r.gate.observed_working
            || self.armed.is_some()
            || self.ready()
            || r.gate.native_refused;
        self.armed = None;
        self.queue.clear();
        r.gate.observed_working = false;
        r.gate.native_refused = false;
        r.native_activity = None;
        r.reservation_floor = r.completed_turns.max(r.gate.captured);
        self.sync_hold(r);
        owed
    }
    pub(super) fn settled(&mut self, r: &mut RuntimeSession, high: u64, revision: u64) -> bool {
        let mut current = revision == r.revision;
        while self.queue.front().is_some_and(|f| f.number <= high) {
            let head = self.queue.pop_front().expect("checked above");
            current = head.revision == r.revision;
        }
        self.sync_hold(r);
        current && !self.ready() && self.armed.is_none() && !self.overflow
    }

    fn arm(&mut self, core: &SessionCore, engine: &Arc<Engine>, r: &mut RuntimeSession) {
        self.armed = Some((Instant::now() + BANK, r.revision));
        self.sync_hold(r);
        if self.running {
            return;
        }
        self.running = true;
        let engine = Arc::downgrade(engine);
        let owner = Arc::downgrade(&core.owner());
        let id = r.id().to_owned();
        let epoch = r.epoch;
        // The debounce clock runs independently of native reads and commits.
        // Repaints move its deadline without spawning a task per chunk.
        tokio::spawn(async move {
            loop {
                let Some(e) = engine.upgrade() else { return };
                let deadline = {
                    let mut state = e.state.lock();
                    let Some((deadline, _)) = state.screens.armed else {
                        state.screens.running = false;
                        return;
                    };
                    deadline
                };
                tokio::time::sleep_until(deadline).await;
                let Some(core) = owner.upgrade() else { return };
                let Ok(session) = core.registry().session(&id) else {
                    return;
                };
                let mut r = session.lock();
                let mut s = e.state.lock();
                if r.is_current(epoch) && r.active() && !r.stop_requested && !r.outgoing {
                    if s.screens.armed.is_some_and(|(at, _)| at > Instant::now()) {
                        continue;
                    }
                    s.screens.freeze(&mut r);
                    e.changed.notify_one();
                }
                s.screens.running = false;
                return;
            }
        });
    }
}

impl SessionCore {
    pub(in crate::methods::sessions::core) fn freeze_turns(&self, r: &mut RuntimeSession) {
        if let Some(e) = self.turns.lock().get(r.id()).cloned() {
            e.state.lock().screens.freeze(r);
        }
    }
    pub(in crate::methods::sessions::core) fn discard(&self, r: &mut RuntimeSession) {
        let e = self.engine(r.id());
        {
            let mut s = e.state.lock();
            s.screens.armed = None;
            s.screens.queue.clear();
        }
        r.gate.deferred = r.gate.captured;
        r.reservation_floor = r.completed_turns.max(r.gate.captured);
        e.changed.notify_one();
    }
    pub(in crate::methods::sessions::core) fn prompt(&self, r: &mut RuntimeSession, at: &str) {
        let engine = self.engine(r.id());
        let mut state = engine.state.lock();
        state.input = true;
        state.native.input(at);
        r.turns_before_input = r.completed_turns.max(r.reservation_floor);
        state.settled = false;
        r.native_turn_settled = false;
        r.native_activity = None;
        r.stall_since = Instant::now();
    }
    pub(in crate::methods::sessions::core) fn output(&self, r: &mut RuntimeSession) {
        if r.outgoing || r.suppress_turns {
            return;
        }
        let engine = self.engine(r.id());
        let mut s = engine.state.lock();
        s.native.screen(r);
        if r.readiness.starting {
            return;
        }
        if r.activity != Working
            && r.activity != NeedsInput
            && !r.gate.observed_working
            && r.record["attentionState"] == "needs-input"
        {
            remove(&mut r.record, "attentionState");
            s.dirty = true;
            engine.changed.notify_one();
        }
        s.update_stall(r);
        let attention = match r.activity {
            Working => {
                s.screens.armed = None;
                s.screens.sync_hold(r);
                if !s.settled {
                    r.native_activity = None;
                }
                Some("working")
            }
            NeedsInput => {
                r.latest_result = Some(Adapter::compact_frame(&r.replay.frame_text(), None));
                Some("needs-input")
            }
            AwaitingInput if r.gate.observed_working => {
                // Loading history or a setup dialog can paint a full work
                // cycle before the provider has consumed the launch prompt.
                if r.inputs
                    .rendered
                    .iter()
                    .any(|e| r.record["initialInstructionId"] == e.target.instruction_id)
                {
                    return;
                }
                if s.settled && !s.input && s.native.owns_end() {
                    r.gate.observed_working = false;
                    r.native_turn_settled = true;
                    Some("done")
                } else {
                    s.screens.arm(self, &engine, r);
                    None
                }
            }
            _ => None,
        };
        if let Some(attention) = attention
            && r.record["attentionState"] != attention
        {
            r.record["attentionState"] = attention.into();
            if attention != "working" {
                r.record["meaningfulUpdatedAt"] = now().into()
            }
            s.dirty = true;
            engine.changed.notify_one();
        }
    }

    pub(in crate::methods::sessions::core) fn begin_turns(
        &self,
        session: &LiveSession,
        prompt: bool,
    ) {
        let (epoch, e) = {
            let mut r = session.lock();
            if !r.active() {
                return;
            }
            if prompt {
                let at = text(&r.record["createdAt"]).to_owned();
                self.prompt(&mut r, &at)
            }
            (r.epoch, self.engine(r.id()))
        };
        let weak = Arc::downgrade(&self.owner());
        let target = Arc::downgrade(session);
        tokio::spawn(async move {
            let mut poll = Instant::now() + QUIET;
            loop {
                let deadline = poll;
                tokio::select! {
                    _=tokio::time::sleep_until(deadline)=>(),
                    _=e.changed.notified()=>(),
                }
                let (Some(core), Some(session)) = (weak.upgrade(), target.upgrade()) else {
                    break;
                };
                {
                    let r = session.lock();
                    if !r.active() || !r.is_current(epoch) || r.outgoing || r.stop_requested {
                        break;
                    }
                }
                let dirty = std::mem::take(&mut e.state.lock().dirty);
                if dirty {
                    let modal = {
                        let r = session.lock();
                        (r.activity == NeedsInput).then_some(r.revision)
                    };
                    let _ = core.registry().persist(&session).await;
                    if let Some(revision) = modal {
                        let _owned = e.serial.lock().await;
                        let _ = core
                            .refresh_preview(&session, epoch, revision, vec![], None)
                            .await;
                    }
                }
                if Instant::now() >= deadline || e.state.lock().screens.ready() {
                    let _ = core.stage(Stage::Reconcile, session, epoch).await;
                    poll = Instant::now() + QUIET;
                }
            }
        });
    }
}
