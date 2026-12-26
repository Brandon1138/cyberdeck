//! One serialized observer per generation. A durable ordinal is reserved
//! before enqueue, and released only by its exact canonical writer receipt.
mod antigravity;
mod screens;
use super::*;
use crate::runtime::observe::{CodexScreenProgress, WorkerTurnObservationAdapter};
use ProviderTerminalActivity::*;
use tokio::{
    sync::{Mutex as Serial, Notify},
    time::Instant,
};

type Adapter = WorkerTurnObservationAdapter<ReplayDigest>;
const QUIET: Duration = Duration::from_millis(1500);
const BANK: Duration = Duration::from_millis(200);

#[derive(Default)]
pub(super) struct Engine {
    serial: Serial<()>,
    state: Mutex<State>,
    changed: Notify,
}
#[derive(Default)]
struct State {
    native: super::generation::Generation,
    progress_revision: u64,
    agy_redraw: Option<antigravity::Redraw>,
    screens: screens::Screens,
    input: bool,
    settled: bool,
    version: Option<String>,
    progress: CodexScreenProgress,
    tokens: Option<u64>,
    dirty: bool,
}
impl State {
    fn update_stall(&mut self, r: &mut RuntimeSession) {
        let tokens = r.replay.token_count();
        let progress = if self.version.is_none() {
            r.replay.version()
        } else if r.provider() == "codex" {
            self.progress.observe(r.replay.input_frame_text())
        } else {
            0
        };
        if self.tokens != tokens || self.progress_revision != progress {
            r.stall_since = Instant::now();
            self.tokens = tokens;
            self.progress_revision = progress;
        }
    }
}
impl SessionCore {
    fn engine(&self, id: &str) -> Arc<Engine> {
        self.turns.lock().entry(id.into()).or_default().clone()
    }
    pub(super) fn human_input(&self, r: &mut RuntimeSession, data: &[u8]) {
        let engine = self.engine(r.id());
        let skip = data == b"\x1b"
            && engine.state.lock().native.bootstrap(r)
            && self
                .registry()
                .effects
                .modal(r)
                .is_some_and(|modal| modal["kind"] == "hook-review");
        if !skip {
            // Every operator edit fences old native evidence. It does not
            // claim an instruction ordinal or change wait delivery history.
            let mut s = engine.state.lock();
            s.native.input(&now());
            s.input = true;
            s.settled = false;
            r.native_activity = None;
            r.native_turn_settled = false;
        }
    }
    pub(super) async fn finish_committed_effects(&self, id: &str) {
        let engine = self.turns.lock().get(id).cloned();
        if let Some(engine) = engine {
            drop(engine.serial.lock().await);
        }
    }
    pub(super) fn reset_engine(&self, id: &str) {
        if let Some(engine) = self.turns.lock().remove(id) {
            engine.changed.notify_one()
        }
        self.native.remove(id)
    }
    pub(super) async fn stage(
        &self,
        stage: Stage,
        session: LiveSession,
        epoch: u64,
    ) -> Result<bool> {
        let id = session.lock().id().to_owned();
        let engine = self.engine(&id);
        let _owned = engine.serial.lock().await;
        let mut first = true;
        loop {
            let before = {
                let r = session.lock();
                (r.completed_turns, r.reservation_floor)
            };
            let readable = self
                .advance(stage, &engine, session.clone(), epoch, first)
                .await?;
            first = false;
            let r = session.lock();
            if !readable
                || (r.completed_turns, r.reservation_floor) == before
                || !engine.state.lock().screens.ready()
                || !matches!(stage, Stage::Reconcile | Stage::Terminal(_) | Stage::Drain)
            {
                return Ok(readable
                    && (stage != Stage::Drain
                        || r.completed_turns >= r.reservation_floor.max(r.gate.captured)));
            }
        }
    }

    async fn advance(
        &self,
        stage: Stage,
        engine: &Engine,
        session: LiveSession,
        epoch: u64,
        first: bool,
    ) -> Result<bool> {
        let id = session.lock().id().to_owned();
        let drain = stage == Stage::Drain;
        let terminal = matches!(stage, Stage::Terminal(_));
        let restore = {
            let r = session.lock();
            if !r.is_current(epoch) || r.gate.commit_poisoned.is_some() {
                return Ok(false);
            }
            if r.headless() || r.suppress_turns {
                return Ok(true);
            }
            if stage == Stage::Capture {
                return Ok(r.gate.deferred <= r.completed_turns);
            }
            stage == Stage::Restore || r.restore_required || drain && first
        };
        if restore {
            let ledger = self
                .assembly
                .turns
                .as_ref()
                .expect("turn port")
                .read_completion_ledger(&id)
                .await?;
            let updates = {
                let mut r = session.lock();
                if !r.is_current(epoch) {
                    return Ok(false);
                }
                r.completed_turns = r
                    .completed_turns
                    .max(ledger["completedTurns"].as_u64().unwrap_or(0));
                r.canonical_turns = r
                    .canonical_turns
                    .max(ledger["canonicalTurns"].as_u64().unwrap_or(0));
                r.restore_required = false;
                let mut state = engine.state.lock();
                if let Some(turns) = ledger["turns"].as_array() {
                    state.native.remember(turns);
                    if r.latest_result.is_none() {
                        r.latest_result = turns
                            .last()
                            .and_then(|row| row["text"].as_str())
                            .map(str::to_owned);
                    }
                }
                let updates = r.inputs.restore(&id, &ledger);
                if let Some(pending) = r.inputs.rendered.last() {
                    state.native.input(&pending.target.rendered_at);
                }
                updates
            };
            self.registry().transitions(updates);
            if stage == Stage::Restore {
                return Ok(true);
            }
            if drain {
                let mut r = session.lock();
                let mut state = engine.state.lock();
                let through = r.completed_turns;
                state.screens.settled(&mut r, through, 0);
                if r.reservation_floor.max(r.gate.captured) <= through {
                    return Ok(true);
                }
                if !state.screens.ready() {
                    return Ok(false);
                }
            }
        }
        let (mut input, revision, screen) = {
            let mut r = session.lock();
            if !r.is_current(epoch) || !drain && (r.outgoing || !r.active() && !terminal) {
                return Ok(false);
            }
            let mut state = engine.state.lock();
            let Some((revision, fallback_text)) = state.screens.current(&mut r, terminal) else {
                return Ok(false);
            };
            let screen = fallback_text.is_some();
            // A launch brief deliberately suppresses screen capture until its
            // native receipt arrives. Poll managed peers even without a frame.
            let managed = matches!(r.record["kind"].as_str(), Some("worker" | "orchestrator"))
                && matches!(r.provider(), "antigravity" | "grok");
            if !screen && !managed && !matches!(r.provider(), "claude" | "codex") {
                return Ok(true);
            }
            let record = &r.record;
            (
                CaptureWorkerTurns {
                    session_id: id.clone(),
                    provider: r.provider().into(),
                    cwd: text(&record["cwd"]).into(),
                    created_at: text(&record["createdAt"]).into(),
                    turn_number: r.completed_turns + 1,
                    initial_instruction_id: record["initialInstructionId"]
                        .as_str()
                        .map(str::to_owned),
                    codex_marker_required: Some(record["codexActorMarker"] == true),
                    allow_fallback: Some(false),
                    allow_codex_bootstrap: Some(state.native.bootstrap(&r)),
                    fallback_text,
                },
                revision,
                screen,
            )
        };
        let attempts = if screen
            && matches!(
                input.provider.as_str(),
                "claude" | "codex" | "antigravity" | "grok"
            ) {
            4
        } else {
            1
        };
        let mut attempt = 0;
        let sample = loop {
            attempt += 1;
            input.allow_fallback = Some(screen && attempt == attempts);
            let request = input.clone();
            let core = self.owner();
            let Ok(mut sample) = blocking(move || core.sample(&request)).await else {
                // A failed observation is never permission to scrape or release
                // the exact ordinal. A later drain can retry the same evidence.
                let mut r = session.lock();
                if r.is_current(epoch) {
                    r.gate.native_refused = true;
                }
                return Ok(false);
            };
            if input.provider == "codex" && input.codex_marker_required == Some(true) {
                let ready = {
                    let r = session.lock();
                    r.revision == revision
                        && r.activity == AwaitingInput
                        && r.is_current(epoch)
                        && engine
                            .state
                            .lock()
                            .native
                            .needs_readiness(&r, &sample.observation)
                };
                self.codex_readiness(&input, &mut sample, ready).await;
            }
            if !sample.observation.turns.is_empty() || attempt == attempts {
                break sample;
            }
            tokio::time::sleep(Duration::from_millis(50 << (attempt - 1))).await;
            let r = session.lock();
            if !r.is_current(epoch) || r.stop_requested || r.outgoing && !drain {
                return Ok(false);
            }
        };
        let mut obs = sample.observation;
        let (readable, high, current) = {
            let mut r = session.lock();
            if !r.is_current(epoch) || r.completed_turns + 1 != input.turn_number {
                return Ok(false);
            }
            let mut s = engine.state.lock();
            if r.stop_requested || r.outgoing && !drain || !screen || !s.screens.ready() {
                obs.turns.retain(|t| t.transport == "provider-native");
            }
            // A missing native sample reveals no progress. Keep the last
            // transcript version so repaints cannot restart a stalled clock.
            if obs.activity_version.is_some() && s.version != obs.activity_version {
                s.version = obs.activity_version.clone();
                // Switch baselines immediately. The next cosmetic redraw is
                // not progress just because a transcript became available.
                s.update_stall(&mut r);
                r.stall_since = Instant::now();
            }
            let candidate = !obs.turns.is_empty();
            // The Stop hook can publish its receipt while another hook is
            // still drawing. Keep the ordinal pending until input reopens
            // or output goes quiet. Never settle a fresh busy screen from
            // a previously observed idle receipt.
            if input.provider == "antigravity"
                && candidate
                && obs.native_source_available == Some(true)
            {
                let ready = !terminal
                    && !drain
                    && !r.outgoing
                    && !r.stop_requested
                    && revision == r.revision
                    && r.activity == AwaitingInput
                    && r.composer.input_ready == Some(true)
                    && !r.composer.occupied
                    && !r.composer.modal_open;
                if !ready {
                    obs.native_readiness = None;
                    if !terminal
                        && !drain
                        && !r.outgoing
                        && !r.stop_requested
                        && r.activity != NeedsInput
                        && antigravity::Redraw::defer(
                            &mut s.agy_redraw,
                            input.turn_number,
                            r.revision,
                            Instant::now(),
                        )
                    {
                        return Ok(false);
                    }
                }
                s.agy_redraw = None;
            }
            s.native.filter(&mut obs, &r.inputs.rendered);
            let before = (
                r.native_activity,
                r.gate.native_available,
                r.gate.native_refused,
            );
            let current = s.native.merge(&mut r, &obs, revision);
            if r.native_activity == Some(Working) {
                r.gate.observed_working = true;
                r.native_turn_settled = false;
            } else if s.native.owns_end() && r.native_activity == Some(AwaitingInput) {
                r.gate.observed_working = false;
            }
            let released = s.native.unstarted(&r, &obs) && s.screens.unstarted(&mut r);
            if released && r.record["attentionState"] == "working" {
                remove(&mut r.record, "attentionState");
                s.dirty = true;
                engine.changed.notify_one();
            }
            let readable = !r.gate.native_refused;
            if obs.turns.is_empty() {
                if screen && candidate && s.screens.ready() {
                    s.screens.reject_duplicate(&mut r);
                }
                let accounted = !screen || candidate || r.reservation_floor <= r.completed_turns;
                let retry = released
                    || r.delivery_held && r.delivery_hold().is_none()
                    || before
                        != (
                            r.native_activity,
                            r.gate.native_available,
                            r.gate.native_refused,
                        );
                drop(s);
                drop(r);
                if retry {
                    self.registry().update(&id);
                }
                return Ok(readable && accounted);
            }
            let through = r.completed_turns + obs.turns.len() as u64;
            r.gate.commit_poisoned = Some(false);
            r.reservation_floor = r.reservation_floor.max(through);
            r.gate.captured = through;
            (readable, through, current)
        };
        let result = self
            .assembly
            .turns
            .as_ref()
            .expect("turn port")
            .commit_provider_turns(obs)
            .await;
        let rows = match result {
            Ok(rows)
                if rows.len() as u64 == high + 1 - input.turn_number
                    && rows
                        .iter()
                        .enumerate()
                        .all(|(i, t)| t["data"]["turnNumber"] == input.turn_number + i as u64) =>
            {
                rows
            }
            result => {
                session.lock().gate.commit_poisoned = Some(true);
                self.registry().update(&id);
                return Err(result.err().unwrap_or_else(|| {
                    internal(
                        "Provider turn commit receipt did not account for every reserved ordinal",
                    )
                }));
            }
        };
        engine.state.lock().native.remember(&rows);
        let mut native = 0;
        for receipt in &rows {
            let d = &receipt["data"];
            let canonical = d["transport"] == "provider-native";
            native += usize::from(canonical);
            self.registry().record_completion(
                &id,
                epoch,
                d["turnNumber"].as_u64().expect("verified"),
                canonical,
                d["outcome"] == "cancelled",
            )?;
        }
        let cancelled = rows
            .last()
            .is_some_and(|t| t["data"]["outcome"] == "cancelled");
        let presentation = {
            let mut r = session.lock();
            if !r.is_current(epoch) {
                return Ok(false);
            }
            r.gate.commit_poisoned = None;
            let mut s = engine.state.lock();
            let head = s.screens.settled(&mut r, high, revision);
            if drain {
                return Ok(true);
            }
            if r.stop_requested || r.outgoing {
                return Ok(false);
            }
            let owns_revision = head && (current || native == 0);
            if owns_revision {
                r.latest_result = rows.last().map(|t| text(&t["text"]).to_owned());
            }
            // One sample can contain a completion followed by the next
            // turn's start, even with no intervening terminal repaint.
            if owns_revision && r.native_activity != Some(Working) {
                r.gate.observed_working = false;
                r.native_turn_settled = native > 0;
                s.settled = native > 0;
                s.input = false;
                if r.activity != NeedsInput {
                    r.activity = AwaitingInput;
                }
                Some(r.revision)
            } else {
                None
            }
        };
        let data = json!({"provider":input.provider,"completionTarget":high});
        let mut event = data.clone();
        let message = if native == 0 {
            event["attempts"] = attempt.into();
            Some((
                "session.turn_scraped",
                "turn recorded from a terminal scrape; the provider transcript did not land in time",
            ))
        } else if !screen {
            event["turns"] = native.into();
            Some((
                "session.turn_reconciled",
                "turn recorded from the provider transcript; the terminal never reported it finishing",
            ))
        } else {
            None
        };
        if let Some((kind, label)) = message {
            let _ = self.registry().event(&id, kind, event).await;
            let _ = self
                .registry()
                .transcript(&id, "lifecycle", "broker", label, data)
                .await;
        }
        if let Some(revision) = presentation {
            let _ = self
                .refresh_preview(&session, epoch, revision, rows, sample.model)
                .await;
            let changed = {
                let mut r = session.lock();
                if super::preview::valid(&r, epoch, revision) && r.native_activity != Some(Working)
                {
                    r.record["attentionState"] = if r.activity == NeedsInput {
                        "needs-input"
                    } else if cancelled {
                        "interrupted"
                    } else {
                        "done"
                    }
                    .into();
                    let at = now();
                    r.record["meaningfulUpdatedAt"] = at.clone().into();
                    r.record["updatedAt"] = at.into();
                    true
                } else {
                    false
                }
            };
            if changed {
                let result = self.registry().persist(&session).await;
                self.registry().update(&id);
                result?;
                return Ok(readable);
            }
        }
        self.registry().update(&id);
        Ok(readable)
    }
}
