//! Generation-local evidence. The canonical ledger may retain history from
//! an older launch. That history cannot consume an input rendered later.
use super::*;
use ProviderTerminalActivity::*;
use indexmap::IndexSet;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Generation {
    input_at: Option<i64>,
    working_at: i64,
    busy_cycle: Option<u64>,
    busy: bool,
    starting: bool,
    turn_id: Option<String>,
    closed: IndexSet<String>,
    evidence: Option<String>,
    view: Option<ProviderTerminalActivity>,
}

fn ms(value: &Value) -> Option<i64> {
    value.as_str().and_then(jsjson::date_parse_ms)
}
fn start(record: &Value) -> i64 {
    if record["generation"].as_u64().unwrap_or(1) > 1 {
        ms(&record["launchRecord"]["resolvedAt"]).unwrap_or(i64::MAX)
    } else {
        ms(&record["createdAt"]).unwrap_or(i64::MAX)
    }
}
impl Generation {
    pub fn bootstrap(&self, r: &RuntimeSession) -> bool {
        r.provider() == "codex"
            && r.record["codexActorMarker"] == true
            && r.record["generation"] == 1
            && r.record["launchRecord"]["mode"] == "launch"
            && r.record.get("initialInstructionId").is_none()
            && r.completed_turns == 0
            && r.inputs.rendered.is_empty()
            && self.input_at.is_none()
    }
    /// The app-server proved this conversation unused after the last apparent
    /// work, so nothing on screen can be a turn. Loading tools also spins the
    /// title. Repaints since the proof do not matter, but later work does.
    pub fn unstarted(&self, r: &RuntimeSession, obs: &WorkerTurnObservation) -> bool {
        self.bootstrap(r)
            && !self.busy
            && !self.starting
            && r.activity == AwaitingInput
            && !r.composer.occupied
            && !r.composer.modal_open
            && obs.turns.is_empty()
            && obs
                .native_bootstrap
                .as_ref()
                .and_then(|b| ms(&b["observedAt"]))
                .is_some_and(|at| at >= start(&r.record) && at > self.working_at)
    }
    // Only a positively bound but ambiguous idle reading needs an
    // app-server probe. A fresh native end already answers the question.
    pub fn needs_readiness(&self, r: &RuntimeSession, obs: &WorkerTurnObservation) -> bool {
        if self.busy
            || self.starting
            || obs.native_activity.as_deref() != Some("idle")
            || self.input_at.is_none() && self.working_at == 0
        {
            return false;
        }
        let Some(evidence) = obs.native_activity_evidence.as_ref() else {
            return false;
        };
        if evidence["id"].as_str() == self.evidence.as_deref() {
            return self.view.is_none_or(|view| view == Unknown);
        }
        let floor = start(&r.record).max(self.input_at.unwrap_or_default());
        ms(&evidence["occurredAt"]).is_some_and(|at| at >= floor && at < self.working_at)
    }
    pub fn input(&mut self, at: &str) {
        self.input_at = Some(jsjson::date_parse_ms(at).unwrap_or(i64::MAX));
        self.view = None;
    }
    pub fn owns_end(&self) -> bool {
        !self.starting
            && !self.busy
            && self.view == Some(AwaitingInput)
            && (self
                .turn_id
                .as_ref()
                .is_some_and(|key| self.closed.contains(key))
                || self
                    .evidence
                    .as_ref()
                    .is_some_and(|key| self.closed.contains(&format!("activity:{key}"))))
    }
    pub fn screen(&mut self, r: &mut RuntimeSession) {
        let cycle = if r.provider() == "codex" {
            r.replay.codex_work_cycle()
        } else {
            None
        };
        let cycle_changed = cycle.is_some_and(|c| Some(c.id) != self.busy_cycle);
        let closing =
            self.busy && cycle.is_some_and(|c| !c.active && self.busy_cycle == Some(c.id));
        self.busy_cycle = cycle.map(|c| c.id);
        self.busy = cycle.is_some_and(|c| c.active);
        if r.activity != Unknown {
            self.starting = r.activity == Working
                && r.provider() == "codex"
                && crate::runtime::observe::codex_starting(r.replay.input_frame_text());
        }
        if cycle_changed || (r.activity == Working && !self.starting && !closing && !self.busy) {
            self.working_at = jsjson::date_parse_ms(&now()).unwrap_or_default();
            self.view = None;
        }
        if r.activity == NeedsInput || r.activity == Working && self.view.is_none() {
            r.native_activity = None;
        }
    }
    pub fn remember(&mut self, rows: &[Value]) {
        for row in rows {
            let d = &row["data"];
            if d["transport"] != "provider-native" {
                continue;
            }
            if let Some(id) = d["semanticTurnId"].as_str() {
                self.closed.insert(id.into());
            }
            if let Some(id) = d["nativeActivityId"].as_str() {
                self.closed.insert(format!("activity:{id}"));
            }
        }
        while self.closed.len() > 100_000 {
            self.closed.shift_remove_index(0);
        }
    }
    pub fn filter(
        &self,
        obs: &mut WorkerTurnObservation,
        rendered: &[crate::runtime::input::RenderedInstruction],
    ) {
        if obs.native_source_available != Some(true) {
            return;
        }
        let mut ids = HashSet::new();
        let mut next = obs.turn_number;
        let stamped = obs
            .native_activity_evidence
            .as_ref()
            .and_then(|e| ms(&e["occurredAt"]))
            .is_some();
        obs.turns.retain(|t| {
            let key = format!("{}:{}", obs.provider, t.provider_turn_id);
            let d = t.data.as_ref().unwrap_or(&Value::Null);
            if self.closed.contains(&key) || !ids.insert(key) {
                return false;
            }
            if let Some(id) = d["nativeActivityId"].as_str() {
                let key = format!("activity:{id}");
                if self.closed.contains(&key) || !ids.insert(key) {
                    return false;
                }
            }
            if t.transport == "provider-native"
                && let Some(entry) = rendered.iter().find(|i| i.target.expected_turn == next)
                && (!stamped
                    || d["nativeTimestampKnown"] == false
                    || jsjson::date_parse_ms(&t.provider_occurred_at)
                        .zip(jsjson::date_parse_ms(&entry.target.rendered_at))
                        .is_none_or(|(end, input)| end < input))
            {
                return false;
            }
            next += 1;
            true
        });
    }
    /// Return true only if this capture can describe the current screen.
    pub fn merge(
        &mut self,
        r: &mut RuntimeSession,
        obs: &WorkerTurnObservation,
        revision: u64,
    ) -> bool {
        if obs.native_source_available.is_none() {
            return r.revision == revision;
        }
        let fresh = revision == r.revision;
        let floor = start(&r.record).max(self.input_at.unwrap_or_default());
        let bootstrap = fresh
            && self.bootstrap(r)
            && !self.busy
            && !self.starting
            && obs.turns.is_empty()
            && obs
                .native_bootstrap
                .as_ref()
                .and_then(|b| ms(&b["observedAt"]))
                .is_some_and(|at| at >= floor.max(self.working_at));
        r.gate.native_available = obs.native_source_available == Some(true);
        r.gate.native_refused = !bootstrap
            && (matches!(
                obs.native_source_status.as_deref(),
                Some("unbound" | "conflict" | "source-error")
            ) || obs.native_source_reason.as_deref()
                == Some("NATIVE_COMPLETION_BOUNDARY_MISSING"));
        if !fresh {
            return false;
        }
        if r.gate.native_refused {
            r.native_activity = Some(match r.activity {
                Working | NeedsInput => r.activity,
                _ => Unknown,
            });
            return false;
        }
        if !r.gate.native_available {
            r.native_activity = None;
            return true;
        }
        let idle = obs.native_activity.as_deref() == Some("idle");
        let evidence = obs.native_activity_evidence.as_ref();
        let at = evidence.and_then(|e| ms(&e["occurredAt"]));
        let current = evidence.is_some()
            && match at {
                None => {
                    r.record["generation"] == 1
                        && self.input_at.is_none()
                        && (!idle || self.working_at == 0)
                }
                Some(t) => t >= floor && (!idle || t >= self.working_at),
            };
        let id = evidence.and_then(|e| e["id"].as_str());
        if self.evidence.as_deref() != id {
            self.evidence = id.map(str::to_owned);
            self.turn_id = evidence
                .and_then(|e| {
                    // Host Claude duration evidence uses the completed
                    // message id directly, without a providerTurnId field.
                    if obs.provider == "claude" && e["kind"] == "turn_duration" {
                        e["id"].as_str()
                    } else {
                        e["providerTurnId"].as_str()
                    }
                })
                .map(|turn| format!("{}:{turn}", obs.provider));
            self.view = Some(match (current, obs.native_activity.as_deref()) {
                (true, Some("working")) => Working,
                (true, Some("idle")) => AwaitingInput,
                _ => Unknown,
            });
        }
        let ready = idle
            && !self.starting
            && !self.busy
            && at.is_some_and(|t| t >= floor)
            && obs.native_readiness.as_ref().is_some_and(|v| {
                v["nativeSessionId"].as_str() == obs.native_session_id.as_deref()
                    && ms(&v["observedAt"]).is_some_and(|t| t >= floor.max(self.working_at))
            });
        if ready {
            self.view = Some(AwaitingInput)
        }
        let activity = match (r.activity, self.view.unwrap_or(Unknown)) {
            (NeedsInput, _) => NeedsInput,
            _ if self.starting || self.busy => Working,
            (Working, Unknown) => Working,
            (AwaitingInput, Unknown) if self.input_at.is_none() && self.working_at == 0 => {
                AwaitingInput
            }
            (_, a) => a,
        };
        r.native_activity = Some(activity);
        current || ready
    }
}
