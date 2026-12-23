//! A phone reply can arrive while a provider is still starting. Wait only
//! before submitting any text, never after an ambiguous terminal write.
use super::*;

const LIMIT: Duration = Duration::from_secs(10);
const STABLE: Duration = Duration::from_millis(500);

impl RuntimeSession {
    pub(super) fn unattended_ready(&mut self, generation: u64) -> Result<bool> {
        self.require_active()?;
        self.interactive()?;
        if self.record["generation"] != generation
            || self.stop_requested
            || self.resuming
            || self.outgoing
            || self.deleting
            || self.inputs.cancelled
        {
            return Err(RegistryError::new(
                "SESSION_NOT_ACTIVE",
                "Session generation changed",
            ));
        }
        if self.controller().is_some()
            || matches!(
                self.record["attachmentState"].as_str(),
                Some("controlled" | "attached")
            )
        {
            return Err(RegistryError::new(
                "NOT_SESSION_CONTROLLER",
                "Another client controls this session",
            ));
        }
        self.refresh();
        if self.composer.modal_open
            || self.activity == ProviderTerminalActivity::NeedsInput
            || matches!(
                self.record["attentionState"].as_str(),
                Some("needs-input" | "needs-approval")
            )
        {
            return Err(RegistryError::new(
                "SESSION_BUSY",
                "A provider prompt requires review",
            ));
        }
        if self.claude_follow_up() {
            return Ok(self.delivery_hold().is_none() && self.inputs.rendered.is_empty());
        }
        // A live Codex remote client or AGY process can precede its composer.
        // Grok buffers framed instructions independently.
        Ok(!matches!(self.provider(), "antigravity" | "codex")
            || (self.composer.input_ready == Some(true)
                && !self.composer.occupied
                && self.activity != ProviderTerminalActivity::Working
                && self.native_activity != Some(ProviderTerminalActivity::Working)))
    }

    pub(super) fn require_unattended(&mut self, generation: u64) -> Result<()> {
        if self.unattended_ready(generation)? {
            Ok(())
        } else {
            Err(RegistryError::new(
                "SESSION_BUSY",
                "The provider input field is not ready",
            ))
        }
    }
}

impl LiveRegistry {
    pub async fn submit_guarded(
        &self,
        id: &str,
        client: Option<&str>,
        message: &str,
        generation: u64,
    ) -> Result<()> {
        self.effects.assert_may_consume(id)?;
        let session = self.session(id)?;
        // A cold AGY worker can still be connecting after ten seconds. Give
        // the first turn the Codex startup budget within the relay's 45s RPC.
        // Keep the generation, control and stable-composer checks on every poll.
        let (epoch, limit) = {
            let r = session.lock();
            let cold = r.provider() == "antigravity" && r.completed_turns == 0;
            (
                r.epoch,
                if cold || r.provider() == "codex" {
                    Duration::from_secs(30)
                } else {
                    LIMIT
                },
            )
        };
        let deadline = Instant::now() + limit;
        let mut stable = None;
        loop {
            let ready = {
                let mut r = session.lock();
                if !r.is_current(epoch) {
                    return Err(RegistryError::new(
                        "SESSION_NOT_ACTIVE",
                        "Session generation changed",
                    ));
                }
                if r.unattended_ready(generation)? && r.human_submissions == 0 {
                    !matches!(r.provider(), "antigravity" | "codex")
                        || stable.get_or_insert_with(Instant::now).elapsed() >= STABLE
                } else {
                    stable = None;
                    false
                }
            };
            if ready {
                return self
                    .submit_inner(id, client, message, Some((generation, epoch)))
                    .await;
            }
            if Instant::now() >= deadline {
                return Err(RegistryError::new(
                    "SESSION_BUSY",
                    "No stable provider input field",
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}
