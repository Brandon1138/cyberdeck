use super::*;

impl LiveRegistry {
    /// Called by the serialized commit owner after the completion becomes durable.
    pub fn record_completion(
        &self,
        id: &str,
        epoch: u64,
        turn: u64,
        canonical: bool,
        cancelled: bool,
    ) -> Result<()> {
        let session = self.session(id)?;
        let (updates, publishing) = {
            let mut r = session.lock();
            if !r.is_current(epoch) || turn <= r.completed_turns {
                return Ok(());
            }
            if turn != r.completed_turns + 1 {
                return Err(retirement_error("INSTRUCTION_TARGET_RETIREMENT_GAP"));
            }
            r.completed_turns = turn;
            if canonical {
                r.canonical_turns += 1;
            }
            // The batch owner checks the frozen frame revision before publishing
            // activity. A durable receipt alone says nothing about newer work.
            if r.gate.commit_poisoned != Some(false) {
                r.native_turn_settled = canonical;
                r.gate.observed_working = false;
            }
            let state = if cancelled { "cancelled" } else { "completed" };
            if r.inputs
                .rendered
                .iter()
                .any(|e| e.target.expected_turn == turn)
            {
                r.outcomes.insert(turn, state);
                if r.outcomes.len() > 64 {
                    r.outcomes.shift_remove_index(0);
                }
            }
            (
                r.inputs.advance(id, state, Some(turn)),
                r.gate.commit_poisoned == Some(false),
            )
        };
        self.transitions(updates);
        // The serialized batch owner publishes its final update after the
        // ordered preview, model and attention writes. A wait must not race
        // those effects by waking on the first ordinal of the batch.
        if !publishing {
            self.update(id);
        }
        Ok(())
    }

    /// The lifecycle barrier must await this before admitting a replacement.
    pub async fn retire_inputs(&self, id: &str) -> Result<()> {
        let session = self.session(id)?;
        let epoch = session.lock().epoch;
        self.retire_generation(&session, epoch).await
    }
    pub(super) async fn retire_generation(&self, session: &LiveSession, epoch: u64) -> Result<()> {
        let serial = session.lock().retire_tail.clone();
        let _owned = serial.lock().await;
        let (id, targets) = {
            let mut r = session.lock();
            if !r.is_current(epoch) {
                return Ok(());
            }
            if r.inputs.failed {
                return Err(retirement_error("INSTRUCTION_TARGET_RETIREMENT_FAILED"));
            }
            let targets = r.inputs.pending(r.completed_turns);
            let gap = r.reservation_floor.max(r.gate.captured) > r.completed_turns;
            r.inputs.retiring = !targets.is_empty() || gap;
            if !r.inputs.retiring {
                return Ok(());
            }
            (r.id().to_owned(), targets)
        };
        let result = async {
            if !self
                .effects
                .stage(Stage::Drain, session.clone(), epoch)
                .await?
            {
                return Err(retirement_error("INSTRUCTION_TARGET_RETIREMENT_FAILED"));
            }
            for target in targets {
                let turn = target.expected_turn;
                let observation = {
                    let r = session.lock();
                    if !r.is_current(epoch) {
                        return Ok(());
                    }
                    if turn > r.completed_turns + 1 {
                        return Err(retirement_error("INSTRUCTION_TARGET_RETIREMENT_GAP"));
                    }
                    (turn > r.completed_turns).then(|| target.cancellation(&r.record))
                };
                let abandoned = observation.is_some();
                if let Some(obs) = observation {
                    self.effects.apply(Effect::Retire(Box::new(obs))).await?;
                }
                let updates = {
                    let mut r = session.lock();
                    if !r.is_current(epoch) {
                        return Ok(());
                    }
                    if abandoned {
                        r.completed_turns = r.completed_turns.max(turn)
                    }
                    let outcome = r.outcomes.shift_remove(&turn);
                    r.inputs.settle(&id, turn, abandoned, outcome)
                };
                self.transitions(updates);
                if abandoned {
                    self.update(&id)
                }
            }
            Ok(())
        }
        .await;
        let released = {
            let mut r = session.lock();
            if !r.is_current(epoch) {
                return Ok(());
            }
            r.inputs.retiring = false;
            // Missing source evidence is retryable under the outgoing epoch.
            // A failed cancellation write remains an indeterminate hard fence.
            if result.is_err() && r.reservation_floor <= r.completed_turns {
                r.inputs.failed = true
            }
            r.boundary()
        };
        if released {
            self.delivery_boundary(&id);
        }
        result
    }
}
fn retirement_error(code: &'static str) -> RegistryError {
    RegistryError::new(code, code)
}
