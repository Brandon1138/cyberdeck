use super::*;

enum Check {
    Stop,
    Wait,
    Press(RenderedInstruction),
    Exhausted(RenderedInstruction, String),
}
impl RuntimeSession {
    fn check(&self, epoch: u64, generation: u64) -> Check {
        if !self.is_current(epoch) || generation != self.verifier || !self.active() {
            return Check::Stop;
        }
        let Some(entry) = self
            .inputs
            .rendered
            .iter()
            .find(|e| e.message_head.is_some())
        else {
            return Check::Stop;
        };
        if entry.state != "rendered" {
            return Check::Stop;
        }
        if self.composer.modal_open
            || matches!(
                self.activity,
                ProviderTerminalActivity::Working | ProviderTerminalActivity::NeedsInput
            )
            || self.native_activity == Some(ProviderTerminalActivity::Working)
        {
            return Check::Wait;
        }
        let Some(content) = self.composer.content.as_deref() else {
            return Check::Stop;
        };
        if !self.composer.occupied
            || !composer_holds_message(
                &normalized_head(content),
                entry.message_head.as_deref().unwrap_or_default(),
                entry.message_length,
            )
        {
            return Check::Stop;
        }
        if entry.submit_presses >= SUBMIT_VERIFY_MAX_PRESSES {
            return Check::Exhausted(entry.clone(), content.into());
        }
        Check::Press(entry.clone())
    }
}
impl LiveRegistry {
    pub fn verify_instruction_submission(
        self: &Arc<Self>,
        id: &str,
        instruction_id: &str,
    ) -> Result<()> {
        let session = self.session(id)?;
        let mut r = session.lock();
        if r.active()
            && r.inputs.rendered.iter().any(|e| {
                e.target.instruction_id == instruction_id
                    && e.state == "rendered"
                    && e.admission.is_some()
                    && e.submit_presses < SUBMIT_VERIFY_MAX_PRESSES
            })
        {
            self.arm_verifier(&session, &mut r);
        }
        Ok(())
    }
    pub(super) fn arm_verifier(self: &Arc<Self>, session: &LiveSession, r: &mut RuntimeSession) {
        abort(&mut r.verify_timer);
        r.verifier += 1;
        if !r.inputs.rendered.iter().any(|e| e.message_head.is_some()) {
            return;
        }
        let (epoch, generation, id) = (r.epoch, r.verifier, r.id().to_owned());
        let target = Arc::downgrade(session);
        let weak = Arc::downgrade(self);
        let timer = tokio::spawn(async move {
            for _ in 0..SUBMIT_VERIFY_MAX_CHECKS {
                tokio::time::sleep(Duration::from_millis(SUBMIT_VERIFY_MS)).await;
                let (Some(reg), Some(session)) = (weak.upgrade(), target.upgrade()) else {
                    return;
                };
                if !reg.recheck(&id, &session, epoch, generation).await {
                    return;
                }
            }
        });
        r.verify_timer = Some(timer.abort_handle());
    }
    /// True asks for another check, bounded by the generation's timer.
    pub(super) async fn recheck(
        &self,
        id: &str,
        session: &LiveSession,
        epoch: u64,
        generation: u64,
    ) -> bool {
        let check = session.lock().check(epoch, generation);
        let entry = match check {
            Check::Stop => return false,
            Check::Wait => return true,
            Check::Exhausted(entry, content) => {
                let text = format!(
                    "instruction still unsent after {} extra Enter presses; the composer holds its text",
                    entry.submit_presses
                );
                let data = json!({
                    "instructionId": entry.target.instruction_id,
                    "expectedTurn": entry.target.expected_turn, "composer": content
                });
                let _ = self
                    .transcript(id, "lifecycle", "broker", &text, data)
                    .await;
                self.update(id);
                return false;
            }
            Check::Press(entry) => entry,
        };
        let guard = if let Some(gate) = &entry.admission {
            match gate.acquire().await {
                Ok(guard) => Some(guard),
                Err(e) => return gate.retry_held(&e),
            }
        } else {
            None
        };
        let press = {
            let mut r = session.lock();
            // The authority lookup can outlive a repaint, a modal or a replacement.
            match r.check(epoch, generation) {
                Check::Wait => return true,
                Check::Press(current) if current.target == entry.target => {}
                _ => return false,
            }
            if r.controller.is_some() && !entry.wake {
                return false;
            }
            if entry.wake
                && (r.human_submissions != 0
                    || r.last_operator.elapsed() < Duration::from_millis(WAKE_OPERATOR_QUIET_MS))
            {
                return true;
            }
            if self.effects.assert_may_consume(id).is_err()
                || r.runtime()
                    .and_then(|p| p.write(entry.submit_key.clone()))
                    .is_err()
            {
                return false;
            }
            r.revision += 1;
            r.stall_since = Instant::now();
            let Some(current) = r
                .inputs
                .rendered
                .iter_mut()
                .find(|e| e.target == entry.target)
            else {
                return false;
            };
            current.submit_presses += 1;
            current.submit_presses
        };
        drop(guard);
        let data = json!({
            "instructionId":entry.target.instruction_id, "expectedTurn":entry.target.expected_turn,
            "press": press
        });
        let _ = self
            .transcript(
                id,
                "lifecycle",
                "broker",
                "instruction re-submitted: the composer still held its text after the write",
                data,
            )
            .await;
        let event = json!({
            "bytes":entry.submit_key.len(), "source":"broker", "resubmit":true,
            "instructionId":entry.target.instruction_id
        });
        let _ = self.event(id, "session.input", event).await;
        true
    }
    pub(super) fn arm_startup(self: &Arc<Self>, session: &LiveSession, r: &mut RuntimeSession) {
        abort(&mut r.startup_timer);
        if !r.active() || !r.awaiting_input_ready() {
            return;
        }
        let deadline = r.readiness.started_at + self.stall;
        let target = Arc::downgrade(session);
        let weak = Arc::downgrade(self);
        let epoch = r.epoch;
        r.startup_timer = Some(
            tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                let (Some(reg), Some(session)) = (weak.upgrade(), target.upgrade()) else {
                    return;
                };
                let id = {
                    let mut r = session.lock();
                    if !r.is_current(epoch) {
                        return;
                    }
                    r.startup_timer = None;
                    if !r.active()
                        || !r.awaiting_input_ready()
                        || r.composer.occupied
                        || r.composer.modal_open
                        || matches!(
                            r.native_activity.unwrap_or(r.activity),
                            ProviderTerminalActivity::Working
                                | ProviderTerminalActivity::NeedsInput
                        )
                    {
                        return;
                    }
                    r.record["attentionState"] = "needs-input".into();
                    let now = timestamp();
                    r.record["updatedAt"] = now.clone().into();
                    r.record["meaningfulUpdatedAt"] = now.into();
                    r.id().to_owned()
                };
                let _ = reg.persist(&session).await;
                reg.update(&id);
            })
            .abort_handle(),
        );
    }
    pub fn finish_initialization(self: &Arc<Self>, id: &str, prompt_in_flight: bool) -> Result<()> {
        let s = self.session(id)?;
        let mut r = s.lock();
        r.gate.observed_working = false;
        r.suppress_turns = false;
        r.readiness.finish_initialization(prompt_in_flight);
        r.refresh();
        r.stall_since = Instant::now();
        self.arm_startup(&s, &mut r);
        Ok(())
    }
}
