use super::*;

/// A contending caller is held immediately. This permit survives every await,
/// including transcript and event effects, and releases even on cancellation.
struct Admission<'a> {
    registry: &'a LiveRegistry,
    session: LiveSession,
    epoch: u64,
    revision: u64,
}
impl Drop for Admission<'_> {
    fn drop(&mut self) {
        let retry = {
            let mut r = self.session.lock();
            if r.epoch != self.epoch {
                return;
            }
            r.admitting = false;
            (std::mem::take(&mut r.contended) && r.boundary()).then(|| r.id().to_owned())
        };
        if let Some(id) = retry {
            self.registry.delivery_boundary(&id)
        }
    }
}
enum Render {
    Wrote(InstructionDelivery, usize),
    Hold(&'static str),
}

impl RuntimeSession {
    // Keep the existing retryable wire reason, but do not describe an
    // already completed Claude turn as a provider startup failure.
    fn held_instruction(&self, reason: &'static str) -> InstructionDelivery {
        let mut delivery = InstructionDelivery::held(reason);
        if reason == "provider-starting"
            && let Some(gap) = self.claude_prompt_gap()
        {
            delivery.detail = Some(gap);
        }
        delivery
    }

    fn wake_hold(&self) -> Option<&'static str> {
        if self.native_activity.unwrap_or(self.activity) == ProviderTerminalActivity::Working
            || self.gate.observed_working
            || !self.inputs.rendered.is_empty()
            || self.human_submissions != 0
        {
            return Some("wake-turn-in-flight");
        }
        if self.composer.occupied {
            return Some("wake-composer-occupied");
        }
        if self.last_operator.elapsed() < Duration::from_millis(WAKE_OPERATOR_QUIET_MS) {
            return Some("wake-operator-active");
        }
        None
    }
}
impl LiveRegistry {
    pub async fn ready_for_instruction(&self, id: &str) -> Result<bool> {
        let session = self.session(id)?;
        let epoch = session.lock().epoch;
        if !self
            .effects
            .stage(Stage::Reconcile, session.clone(), epoch)
            .await?
        {
            return Ok(false);
        }
        let r = session.lock();
        Ok(r.is_current(epoch) && r.handle.is_some() && r.delivery_hold().is_none())
    }
    pub(super) fn check_wake(&self, id: &str) {
        let Ok(session) = self.session(id) else {
            return;
        };
        {
            let mut r = session.lock();
            if r.held_wake.is_none() || r.active() && r.wake_hold() == r.held_wake {
                return;
            }
            r.clear_wake();
        }
        self.delivery_boundary(id)
    }
    fn assert_wake(self: &Arc<Self>, session: &LiveSession, r: &mut RuntimeSession) -> Result<()> {
        let Some(reason) = r.wake_hold() else {
            r.clear_wake();
            return Ok(());
        };
        r.held_wake = Some(reason);
        if reason == "wake-operator-active" && r.quiet_timer.is_none() {
            let weak = Arc::downgrade(self);
            let target = Arc::downgrade(session);
            let epoch = r.epoch;
            let mut deadline = r.last_operator + Duration::from_millis(WAKE_OPERATOR_QUIET_MS);
            let id = r.id().to_owned();
            r.quiet_timer = Some(
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep_until(deadline).await;
                        let (Some(reg), Some(session)) = (weak.upgrade(), target.upgrade()) else {
                            return;
                        };
                        {
                            let mut r = session.lock();
                            if !r.is_current(epoch) || r.held_wake.is_none() {
                                return;
                            }
                            deadline =
                                r.last_operator + Duration::from_millis(WAKE_OPERATOR_QUIET_MS);
                            if Instant::now() < deadline {
                                continue;
                            }
                            r.held_wake = None;
                            r.quiet_timer = None;
                        }
                        reg.delivery_boundary(&id);
                        return;
                    }
                })
                .abort_handle(),
            );
        }
        Err(RegistryError::new("WAKE_HELD", reason))
    }
    fn admit<'a>(
        self: &'a Arc<Self>,
        session: &LiveSession,
        id: &str,
        input: &Instruction,
    ) -> Result<std::result::Result<(Admission<'a>, Adapter, bool), &'static str>> {
        let mut r = session.lock();
        let wake = input.wake(id, &r.record);
        if r.record["executionState"] == "active" {
            if !wake && r.controller.is_some() {
                return Err(refused());
            }
            r.interactive()?;
            if wake {
                r.settled()?;
                self.assert_wake(session, &mut r)?;
            }
        }
        let adapter = self.adapter(r.provider())?;
        if r.admitting {
            r.contended = true;
            return Ok(Err("admission-in-progress"));
        }
        if let Some(reason) = r.delivery_hold() {
            return Ok(Err(reason));
        }
        r.admitting = true;
        r.revision += 1;
        Ok(Ok((
            Admission {
                registry: self,
                session: session.clone(),
                epoch: r.epoch,
                revision: r.revision,
            },
            adapter,
            wake,
        )))
    }
    async fn preflight(&self, a: &Admission<'_>) -> Result<Option<&'static str>> {
        let stage = |kind| self.effects.stage(kind, a.session.clone(), a.epoch);
        if !stage(Stage::Capture).await? {
            return Ok(Some("completion-reconcile-pending"));
        }
        let restore = a.session.lock().restore_required;
        if restore && !stage(Stage::Restore).await.unwrap_or(false) {
            return Ok(Some("completion-restore-pending"));
        }
        match stage(Stage::Reconcile).await {
            Ok(true) => {}
            Ok(false) => return Ok(Some("completion-reconcile-pending")),
            Err(_) => {
                return Ok(Some(
                    a.session
                        .lock()
                        .delivery_hold()
                        .unwrap_or("completion-reconcile-pending"),
                ));
            }
        }
        let r = a.session.lock();
        Ok(if !r.active() {
            Some("worker-terminal")
        } else if !r.is_current(a.epoch) || r.revision != a.revision || r.restore_required {
            Some("observation-changed")
        } else {
            r.delivery_hold()
        })
    }
    fn render(
        self: &Arc<Self>,
        a: &Admission<'_>,
        adapter: &Adapter,
        input: &Instruction,
        wake: bool,
    ) -> Result<Render> {
        let mut r = a.session.lock();
        if !r.is_current(a.epoch) || r.revision != a.revision || r.restore_required {
            return Ok(Render::Hold("observation-changed"));
        }
        if let Some(reason) = r.delivery_hold() {
            return Ok(Render::Hold(reason));
        }
        if r.controller.is_some() && !wake {
            return Err(refused());
        }
        if wake {
            self.assert_wake(&a.session, &mut r)?
        }
        self.effects.assert_may_consume(r.id())?;
        let data = adapter.submit_input(&input.message, &r.record)?;
        let bytes = data.len();
        let at = timestamp();
        let expected_turn = r
            .reservation_floor
            .max(r.completed_turns)
            .max(r.gate.captured)
            + 1;
        // The entire admission/write interval is synchronous. The echo waits on this same lock.
        r.runtime()?.write(data)?;
        if let Some(id) = &input.instruction_id {
            let target = InstructionTurnTarget {
                instruction_id: id.clone(),
                expected_turn,
                rendered_at: at.clone(),
            };
            r.inputs.remember(target.clone());
            r.inputs.rendered.push(RenderedInstruction::new(
                target,
                input,
                adapter.submit_key(),
                wake,
            ));
        }
        r.stall_since = Instant::now();
        if let Some(record) = r.record.as_object_mut() {
            record.shift_remove("attentionState");
        }
        r.record["meaningfulUpdatedAt"] = at.clone().into();
        self.effects.rendered(&mut r, &at);
        self.arm_verifier(&a.session, &mut r);
        Ok(Render::Wrote(
            InstructionDelivery {
                state: "rendered",
                hold: None,
                detail: None,
                expected_turn: Some(expected_turn),
                at,
            },
            bytes,
        ))
    }
    /// Re-enter admission only after asynchronous preflight has finished.
    /// The caller already owns binding authority on this blocking worker.
    pub(crate) fn render_preflighted(
        self: &Arc<Self>,
        id: &str,
        input: &Instruction,
        epoch: u64,
        revision: u64,
        permitted: bool,
    ) -> Result<(InstructionDelivery, usize)> {
        let session = self.session(id)?;
        let held = |reason| {
            let mut r = session.lock();
            r.delivery_held = reason != "worker-terminal" && !delivery_hold_failed(reason);
            if reason == "provider-starting" && r.startup_timer.is_none() {
                self.arm_startup(&session, &mut r)
            }
            Ok((r.held_instruction(reason), 0))
        };
        let (a, adapter, wake) = match self.admit(&session, id, input)? {
            Ok(parts) => parts,
            Err(reason) => return held(reason),
        };
        if !permitted || a.epoch != epoch || a.revision != revision + 1 {
            return held("observation-changed");
        }
        match self.render(&a, &adapter, input, wake)? {
            Render::Hold(reason) => held(reason),
            Render::Wrote(delivery, n) => Ok((delivery, n)),
        }
    }

    pub async fn submit_instruction(
        self: &Arc<Self>,
        id: &str,
        input: Instruction,
    ) -> Result<InstructionDelivery> {
        self.effects.assert_may_consume(id)?;
        let session = self.session(id)?;
        let (admission, adapter, wake) = match self.admit(&session, id, &input)? {
            Ok(v) => v,
            Err(hold) => return self.hold(&session, id, &input, hold).await,
        };
        if let Some(hold) = self.preflight(&admission).await? {
            return self.hold(&session, id, &input, hold).await;
        }
        let _authority = if let Some(gate) = &input.admission {
            Some(gate.acquire().await?)
        } else {
            None
        };
        let (delivery, bytes) = match self.render(&admission, &adapter, &input, wake)? {
            Render::Hold(hold) => return self.hold(&session, id, &input, hold).await,
            Render::Wrote(delivery, bytes) => (delivery, bytes),
        };
        let mut data = input.metadata.clone();
        if !data.is_object() {
            data = json!({})
        }
        data["instructionState"] = "rendered".into();
        data["expectedTurn"] = delivery.expected_turn.into();
        data["renderedAt"] = delivery.at.clone().into();
        if let Some(instruction_id) = input.instruction_id {
            data["instructionId"] = instruction_id.into()
        }
        self.transcript(id, "instruction", input.source, &input.message, data)
            .await?;
        self.persist(&session).await?;
        self.event(
            id,
            "session.input",
            json!({"bytes":bytes,"source":input.source}),
        )
        .await?;
        Ok(delivery)
    }
    async fn hold(
        self: &Arc<Self>,
        session: &LiveSession,
        id: &str,
        input: &Instruction,
        reason: &'static str,
    ) -> Result<InstructionDelivery> {
        let terminal = reason == "worker-terminal";
        let (result, mut data) = {
            let mut r = session.lock();
            let result = r.held_instruction(reason);
            let mut data = json!({"instructionState":result.state,"holdReason":reason});
            if terminal {
                data["executionState"] = r.record["executionState"].clone()
            } else {
                r.delivery_held = !delivery_hold_failed(reason);
                if reason == "provider-starting" && r.startup_timer.is_none() {
                    self.arm_startup(session, &mut r);
                }
                data["detail"] = result.detail.into();
            }
            (result, data)
        };
        data["source"] = input.source.into();
        if let Some(instruction_id) = &input.instruction_id {
            data["instructionId"] = instruction_id.clone().into()
        }
        self.transcript(
            id,
            "lifecycle",
            "broker",
            if terminal {
                "instruction undelivered"
            } else {
                "instruction held"
            },
            data,
        )
        .await?;
        if !terminal {
            self.event(
                id,
                "session.input",
                json!({"bytes":0,"source":input.source,"held":reason,"detail":result.detail}),
            )
            .await?
        }
        Ok(result)
    }
}
