use super::*;
use ProviderTerminalActivity::*;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Queue {
    running: bool,
    closed: bool,
    recover: bool,
    pending: VecDeque<(SessionUpdate, Option<Value>)>,
}
impl SessionCore {
    pub(in crate::methods::sessions) fn operator_edit(&self, record: &Value, unlink: Option<&str>) {
        let id = text(&record["id"]);
        if let Ok(session) = self.registry().session(id) {
            let mut r = session.lock();
            if let Some(deleted) = unlink {
                if r.record["parentSessionId"] == deleted {
                    remove(&mut r.record, "parentSessionId")
                }
                if let Some(children) = r.record["childIds"].as_array_mut() {
                    children.retain(|v| v != deleted)
                }
            }
            for key in ["name", "pinned", "projectRoot", "displayOrder", "updatedAt"] {
                if let Some(value) = record.get(key) {
                    r.record[key] = value.clone()
                } else {
                    remove(&mut r.record, key)
                }
            }
        }
        self.sessions.session_updated();
    }
    pub(in crate::methods::sessions) fn forget(&self, id: &str) {
        self.registry().remove(id);
        self.reset_engine(id);
        self.cancel_scout(id);
        self.scouts.lock().remove(id);
        self.sessions.session_updated();
    }
    pub(super) fn observe(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let owner = weak.clone();
        let _ = self
            .sessions
            .shared
            .observe
            .set(Box::new(move |id, committed| {
                let core = owner.upgrade()?;
                let session = core.registry().session(id).ok()?;
                let mut r = session.lock();
                if r.handle.is_none()
                    || r.inputs.cancelled
                    || !r.record["exitCode"].is_null()
                    || r.record["generation"] != committed["generation"]
                    || r.record["pid"] != committed["pid"]
                {
                    return None;
                }
                Some((r.record.clone(), core.truth(&mut r)))
            }));
        let guard = self.registry().bus.subscribe(move |e| {
            let Some(core) = weak.upgrade() else { return };
            let truth = if let SessionUpdate::Session(id) = e {
                core.sessions.session_updated();
                if let Some(update) = core.sessions.shared.fleet_invalidate.get() {
                    update()
                }
                core.worker_truth(id).ok()
            } else {
                None
            };
            let mut queue = core.updates.lock();
            if queue.closed {
                return;
            }
            if queue
                .pending
                .back()
                .is_some_and(|(prev, t)| prev == e && *t == truth)
            {
                return;
            }
            // Bound fan-out under a slow durable writer. Prefer coalescing
            // refreshes, keep ordered instruction transitions, and request a
            // ledger catch-up if even transition-only traffic fills the queue.
            if queue.pending.len() >= 4096 {
                queue.recover = true;
                if let Some(i) = queue
                    .pending
                    .iter()
                    .position(|(v, _)| !matches!(v, SessionUpdate::InstructionState(_)))
                {
                    queue.pending.remove(i);
                } else {
                    return;
                }
            }
            queue.pending.push_back((e.clone(), truth));
            if queue.running {
                return;
            }
            queue.running = true;
            drop(queue);
            let _task = writers::spawn(move || core.publish());
        });
        *self.observer.lock() = Some(guard);
    }
    pub(super) async fn drain_updates(&self) {
        self.observer.lock().take();
        self.updates.lock().closed = true;
        loop {
            let done = self.idle.notified();
            if !self.updates.lock().running {
                return;
            }
            done.await;
        }
    }
    fn publish(&self) {
        loop {
            let next = {
                let mut queue = self.updates.lock();
                if let Some(next) = queue.pending.pop_front() {
                    next
                } else if std::mem::take(&mut queue.recover) {
                    drop(queue);
                    if let Some(feed) = self.feed() {
                        let _ = feed.recover_pending_instructions();
                        for row in self.registry().list() {
                            let id = text(&row["id"]);
                            if let Ok(truth) = self.worker_truth(id) {
                                let _ = feed.session_updated(id, &truth);
                            }
                        }
                    }
                    continue;
                } else {
                    queue.running = false;
                    self.idle.notify_waiters();
                    return;
                }
            };
            let Some(feed) = self.feed() else { continue };
            match next {
                (SessionUpdate::Session(id), Some(truth)) => {
                    let _ = feed.session_updated(&id, &truth);
                }
                (
                    SessionUpdate::ControllerReleased(id) | SessionUpdate::DeliveryBoundary(id),
                    _,
                ) => {
                    let _ = feed.flush_instructions(&id);
                }
                (SessionUpdate::InstructionState(update), _) => {
                    let _ = feed.instruction_state(&json!(update));
                }
                _ => (),
            }
        }
    }

    pub(in crate::methods::sessions) fn cursor(&self) -> u64 {
        self.sessions.cursor()
    }

    pub fn worker_capacity(&self) -> Value {
        json!({"activeWorkers":self.registry().active_worker_count(),"maxConcurrentWorkers":self.ceiling})
    }
    pub fn resolve_reattach_target(&self, id: &str) -> Value {
        if let Ok(session) = self.registry().session(id) {
            let r = session.lock();
            let active = r.record["executionState"] == "active";
            if active && r.controller().is_some() {
                return json!({"status":"unavailable","record":r.record});
            }
            if active
                || !r.record["exitCode"].is_null()
                    && matches!(text(&r.record["attentionState"]), "interrupted" | "done")
            {
                return json!({"status":"ready","record":r.record,"requiresResume":!active});
            }
        }
        json!({"status":"stale"})
    }

    pub fn worker_truth(&self, id: &str) -> Result<Value> {
        let session = self.registry().session(id)?;
        let mut r = session.lock();
        Ok(self.truth(&mut r))
    }
    pub(super) fn truth(&self, r: &mut RuntimeSession) -> Value {
        let record = &r.record;
        let pending = r.inputs.rendered.len();
        let completed = r.completed_turns;
        let scout = &record["scout"];
        let succeeded = scout["terminalState"] == "complete"
            && scout["reportState"] == "complete"
            && scout["canary"]["status"] == "verified";
        let mut truth = json!({"completedTurns":completed,"canonicalTurns":r.canonical_turns,"pendingInstructions":pending,
            "composerOccupied":r.composer.occupied,"modalOpen":r.composer.modal_open,"taskOutcome":if succeeded{"succeeded"}else{"unknown"}});
        let termination = &record["termination"];
        let activity = r.native_activity.unwrap_or(r.activity);
        let seconds = r.stall_since.elapsed().as_secs();
        let window = self.config["workerStallSeconds"].as_u64().unwrap_or(60);
        let mut stalled = None;
        let claude_gap = if r.claude_follow_up() {
            r.claude_prompt_gap().or_else(|| match r.delivery_hold() {
                Some("provider-busy") => Some("Newer work has no matching completion evidence."),
                Some("native-evidence-unavailable") => {
                    Some("Current Claude activity is unconfirmed by the bound transcript.")
                }
                _ => None,
            })
        } else {
            None
        };
        let (state, detail): (&str, String) = if r.terminal_finalizing {
            truth["composerOccupied"] = false.into();
            truth["modalOpen"] = false.into();
            truth["taskOutcome"] = "unknown".into();
            (
                "unknown",
                "Provider process exited; final completion evidence is being settled".into(),
            )
        } else if matches!(
            text(&termination["kind"]),
            "session-limit" | "prompt-too-long"
        ) {
            truth["providerLimit"] = json!({"kind":termination["kind"],"reason":termination["reason"],"detail":termination["detail"]});
            ("provider-limit", text(&termination["reason"]).into())
        } else if scout["terminalState"] == "budget_exhausted" {
            (
                "stopped",
                "Scout budget exhausted before a decision card was verified".into(),
            )
        } else if scout["terminalState"] == "failed" {
            (
                "failed",
                "Scout failed without a verified decision card".into(),
            )
        } else {
            match text(&record["executionState"]){
            "errored"=>("errored","Provider session took an unrecoverable fault".into()),
            _ if termination["kind"]=="provider-fault"=>("errored",text(&termination["reason"]).into()),
            "cancelled" if record["attentionState"]=="interrupted"=>("interrupted","Broker lost the previous process generation; its exit was not observed".into()),
            _ if record["exitCode"].is_null()&&(r.stop_requested||record["attentionState"]=="stopping")=>("stopping","Stop requested; waiting for the provider process to exit".into()),
            "cancelled"=>("stopped","Stopped on request".into()),
            "failed"=>("failed",format!("Provider process exited {}",record["exitCode"].as_i64().map(|n|n.to_string()).unwrap_or_else(||"abnormally".into()))),
            "exited" if r.stop_requested||record["attentionState"]=="stopped"=>("stopped","Stopped on request".into()),
            "exited"=>("exited",termination["reason"].as_str().unwrap_or("Provider process exited cleanly").into()),
            "starting"=>("starting","Provider process launching".into()),
            _ if r.composer.modal_open||activity==NeedsInput=>("blocked-modal",if r.composer.occupied{"Blocked on a provider prompt with unsent text in the composer"}else{"Blocked on a provider prompt; no turn will run until it is answered"}.into()),
            _ if r.composer.occupied&&activity!=Working=>("blocked-composer","Unsent text is sitting in the provider composer; no turn is running".into()),
            _ if completed>0 && (r.awaiting_input_ready() || claude_gap.is_some()) && activity!=Working=>{
                // A receipt ends a turn. It does not establish a safe input
                // boundary, nor can a held follow-up restart the provider.
                let held = r.delivery_held;
                truth["inputReadiness"] = if held { "delivery-held" } else { "unconfirmed" }.into();
                let reason = if held { "Message held until the input box is ready" } else { "Input readiness is unconfirmed" };
                let mut detail = format!("{reason} after {completed} settled turn(s)");
                if let Some(gap) = claude_gap {
                    detail.push_str(". ");
                    detail.push_str(gap);
                }
                ("unknown", detail)
            }
            _ if r.awaiting_input_ready()&&activity!=Working=>{
                if let Some(n)=r.readiness.stalled_for_seconds(window){
                    stalled=Some(n);
                    truth["stallKind"]="startup".into();
                    let frame=r.replay.frame_text().split_whitespace().collect::<Vec<_>>().join(" ");
                    let suffix=if frame.is_empty(){String::new()}else{format!("; {}",jsjson::utf16_slice(&frame,-240,None))};
                    ("stalled",format!("Provider startup needs attention after {n}s: no recognized input surface{suffix}"))
                }else{("starting","Waiting for a recognized provider input surface; automated instructions remain queued".into())}
            }
            _ if activity==Working&&r.gate.observed_working&&!r.native_turn_settled&&r.active()&&seconds>=window=>{
                stalled=Some(seconds);
                // Retain the progress watchdog for waiters. Quiet time is
                // observational and is not evidence that the provider hung.
                truth["stallKind"]="no-progress".into();
                ("stalled",format!("No observed turn progress for {seconds}s; this does not prove a deadlock"))
            }
            _ if activity==Working=>("working","Provider turn in flight".into()),
            _ if activity!=AwaitingInput&&r.composer.input_ready!=Some(true)=>("unknown","Current provider activity is unrecognized; no idle or completion claim is available".into()),
            _ if pending>0=>("idle",format!("Idle with {pending} instruction(s) accepted but not yet submitted")),
            _=>("idle",format!("Idle after {completed} settled turn(s)")),
        }
        };
        truth["state"] = state.into();
        truth["terminal"] = matches!(
            state,
            "provider-limit" | "failed" | "errored" | "stopped" | "interrupted" | "exited"
        )
        .into();
        truth["detail"] = detail.into();
        if state == "blocked-modal"
            && let Some(modal) = self.registry().effects.modal(r)
        {
            if modal["kind"] == "workspace-trust" && matches!(r.provider(), "claude" | "codex") {
                truth["detail"] = if modal["answers"].as_array().is_none_or(Vec::is_empty) {
                    "Folder trust needs operator inspection. No verified answer is available for this screen."
                } else if record["kind"] == "orchestrator" {
                    "Folder trust requires an operator modal-answers grant on the primary repository. Inspect the path and use cyberdeck_orchestrator_answer_modal with this fingerprint and an offered answer."
                } else {
                    "Folder trust requires an operator modal-answers grant on the primary repository. Inspect the path and use worker_ctl answer_modal with this fingerprint and an offered answer."
                }.into();
            }
            truth["modal"] = modal
        }
        if let Some(seconds) = stalled {
            truth["stalledForSeconds"] = seconds.into()
        }
        if !r.terminal_finalizing {
            if state != "unknown" {
                r.last_confirmed = Some(json!({"state":state,"at":now()}))
            } else if let Some(last) = &r.last_confirmed {
                truth["lastConfirmed"] = last.clone();
                if truth.get("inputReadiness").is_none() {
                    truth["detail"] = format!(
                        "Activity observation unavailable; last confirmed {} at {}",
                        text(&last["state"]),
                        text(&last["at"])
                    )
                    .into();
                }
            }
        }
        truth
    }
}
