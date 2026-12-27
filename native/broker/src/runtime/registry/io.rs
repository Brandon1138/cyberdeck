use super::*;

impl RuntimeSession {
    pub fn settled(&self) -> Result<()> {
        if self.terminal_finalizing {
            return Err(RegistryError::new(
                "SESSION_NOT_ACTIVE",
                "Session is finalizing its last durable turn",
            ));
        }
        Ok(())
    }
    pub fn interactive(&self) -> Result<()> {
        if self.headless() {
            return Err(RegistryError::new(
                "SESSION_BUSY",
                "A headless Scout is one-shot and accepts no follow-up input; launch a new Scout probe",
            ));
        }
        Ok(())
    }
    fn control(&self, client: Option<&str>) -> Result<()> {
        if self.controller.is_some() && self.controller() != client {
            return Err(RegistryError::new(
                "NOT_SESSION_CONTROLLER",
                "Another client controls this session",
            ));
        }
        Ok(())
    }
    pub(super) fn require_active(&self) -> Result<()> {
        self.settled()?;
        if !self.active() {
            return Err(RegistryError::new(
                "SESSION_NOT_ACTIVE",
                "Session is not active",
            ));
        }
        Ok(())
    }
    fn detach(&mut self, client: &str) -> (bool, bool) {
        let released = self.controller() == Some(client);
        if released {
            self.controller = None
        }
        let detached = self.watchers.shift_remove(client).is_some() || released;
        if detached {
            self.attachment_state()
        }
        (detached, released)
    }
}
/// Includes cancellation of the persistence future, not just its error path.
struct HumanSubmission<'a> {
    registry: &'a LiveRegistry,
    session: LiveSession,
    id: &'a str,
}
impl Drop for HumanSubmission<'_> {
    fn drop(&mut self) {
        let held = {
            let mut r = self.session.lock();
            r.human_submissions -= 1;
            r.held_wake.is_some()
        };
        if held {
            self.registry.delivery_boundary(self.id)
        }
    }
}

impl LiveRegistry {
    pub async fn attach(
        &self,
        id: &str,
        client: &str,
        mode: AttachmentMode,
        sink: Sink,
    ) -> Result<Bytes> {
        let session = self.session(id)?;
        let serial = session.lock().attachment_tail.clone();
        let _owned = serial.lock().await;
        let (replay, epoch) = {
            let mut r = session.lock();
            r.settled()?;
            if !r.active() {
                return Err(RegistryError::new(
                    "SESSION_NOT_ACTIVE",
                    "Session is not active; resume it before attaching",
                ));
            }
            r.runtime()?;
            match mode {
                AttachmentMode::Control => {
                    if r.controller.is_some() && r.controller() != Some(client) {
                        return Err(RegistryError::new(
                            "SESSION_ALREADY_CONTROLLED",
                            "Session already has a controller",
                        ));
                    }
                    r.controller = Some((client.into(), sink));
                    r.watchers.shift_remove(client);
                }
                AttachmentMode::Watch => {
                    r.watchers.insert(client.into(), sink);
                }
            }
            r.attachment_state();
            // Snapshot under the same lock that selects live recipients, before
            // persisting the attachment can yield to another output callback.
            (r.published.snapshot(), r.epoch)
        };
        let mode = if mode == AttachmentMode::Control {
            "control"
        } else {
            "watch"
        };
        if let Err(e) = self
            .event(
                id,
                "session.attached",
                json!({"clientId":client,"mode":mode}),
            )
            .await
        {
            let mut r = session.lock();
            if r.is_current(epoch) {
                r.detach(client);
            }
            return Err(e);
        }
        Ok(replay)
    }
    pub async fn detach(&self, id: &str, client: &str) -> Result<()> {
        let session = self.session(id)?;
        let serial = session.lock().attachment_tail.clone();
        let _owned = serial.lock().await;
        let (detached, released) = session.lock().detach(client);
        if !detached {
            return Ok(());
        }
        self.event(id, "session.detached", json!({"clientId":client}))
            .await?;
        if released {
            self.bus
                .notify(SessionUpdate::ControllerReleased(id.into()))
        }
        Ok(())
    }
    pub async fn release_client(&self, client: &str) -> Result<()> {
        let ids = self.sessions.read().keys().cloned().collect::<Vec<_>>();
        for id in ids {
            self.detach(&id, client).await?
        }
        Ok(())
    }
    pub async fn write(&self, id: &str, client: Option<&str>, data: Bytes) -> Result<()> {
        let session = self.session(id)?;
        self.write_to(id, client, data, &session, None, None).await
    }
    async fn write_to(
        &self,
        id: &str,
        client: Option<&str>,
        data: Bytes,
        session: &LiveSession,
        epoch: Option<u64>,
        expected_generation: Option<u64>,
    ) -> Result<()> {
        self.effects.assert_may_consume(id)?;
        let bytes = data.len();
        {
            let mut r = session.lock();
            r.require_active()?;
            r.interactive()?;
            r.control(client)?;
            if !r.is_current(epoch.unwrap_or(r.epoch)) {
                return Err(RegistryError::new(
                    "SESSION_NOT_ACTIVE",
                    "Session is not active",
                ));
            }
            if let Some(generation) = expected_generation {
                r.require_unattended(generation)?;
            }
            // A focus report reaches the PTY unchanged but proves no keyboard activity.
            if bytes > 0 && !matches!(data.as_ref(), b"\x1b[I" | b"\x1b[O") {
                if client.is_some() && r.controller() == client {
                    r.last_operator = Instant::now()
                }
                r.revision += 1;
                self.effects.human_input(&mut r, &data);
            }
            r.runtime()?.write(data)?;
        }
        self.event(id, "session.input", json!({"bytes":bytes}))
            .await
    }
    pub async fn submit(&self, id: &str, client: Option<&str>, message: &str) -> Result<()> {
        self.submit_inner(id, client, message, None).await
    }
    pub(super) async fn submit_inner(
        &self,
        id: &str,
        client: Option<&str>,
        message: &str,
        guard: Option<(u64, u64)>,
    ) -> Result<()> {
        self.effects.assert_may_consume(id)?;
        let session = self.session(id)?;
        let (data, epoch) = {
            let mut r = session.lock();
            r.settled()?;
            r.interactive()?;
            r.control(client)?;
            if let Some((generation, epoch)) = guard {
                if !r.is_current(epoch) || r.human_submissions != 0 {
                    return Err(RegistryError::new("SESSION_BUSY", "Input boundary changed"));
                }
                r.require_unattended(generation)?;
            }
            let data = self
                .adapter(r.provider())?
                .submit_input(message, &r.record)?;
            r.human_submissions += 1;
            r.stall_since = Instant::now();
            (data, r.epoch)
        };
        let _submission = HumanSubmission {
            registry: self,
            session: session.clone(),
            id,
        };
        self.transcript(id, "prompt", "human", message, json!({}))
            .await?;
        {
            let mut r = session.lock();
            if !r.is_current(epoch) {
                return Err(RegistryError::new(
                    "SESSION_NOT_ACTIVE",
                    "Session is not active",
                ));
            }
            if let Some(record) = r.record.as_object_mut() {
                record.shift_remove("attentionState");
            }
            r.record["meaningfulUpdatedAt"] = timestamp().into();
        }
        self.persist(&session).await?;
        self.write_to(id, client, data, &session, Some(epoch), guard.map(|g| g.0))
            .await
    }
    pub fn resize(&self, id: &str, client: Option<&str>, cols: u16, rows: u16) -> Result<()> {
        let session = self.session(id)?;
        let r = session.lock();
        r.require_active()?;
        r.control(client)?;
        r.runtime()?.resize(cols, rows)
    }
    pub async fn answer_modal(&self, id: &str, fingerprint: &str, answer: &str) -> Result<Value> {
        self.effects.assert_may_consume(id)?;
        let session = self.session(id)?;
        let attempt = {
            let mut r = session.lock();
            r.require_active()?;
            if r.controller.is_some() {
                return Err(RegistryError::new(
                    "SESSION_BUSY",
                    delivery_detail("human-controller"),
                ));
            }
            r.interactive()?;
            r.refresh();
            let descriptor = if r.handle.is_some()
                && (r.composer.modal_open || r.activity == ProviderTerminalActivity::NeedsInput)
            {
                self.effects.modal(&r)
            } else {
                None
            };
            let provider = r.provider().to_owned();
            answer_worker_modal(
                &provider,
                descriptor.as_ref(),
                fingerprint,
                answer,
                |data| {
                    if matches!(provider.as_str(), "claude" | "codex")
                        && descriptor
                            .as_ref()
                            .is_some_and(|d| d["kind"] == "workspace-trust")
                    {
                        if r.trust_answered {
                            return Err(RegistryError::new(
                                "SESSION_BUSY",
                                "Folder decision already sent",
                            ));
                        }
                        r.trust_answered = true;
                    }
                    r.runtime()?.write(data)?;
                    r.stall_since = Instant::now();
                    r.revision += 1;
                    Ok(())
                },
            )?
        };
        if attempt["status"] == "pressed" {
            let d = &attempt["descriptor"];
            let data = json!({
                "provider": d["provider"], "kind": d["kind"],
                "fingerprint": d["fingerprint"], "answer": attempt["answer"]["id"]
            });
            self.event(id, "session.modal_answered", data).await?;
        }
        Ok(attempt)
    }
    pub fn runtime_presence(&self, id: &str) -> Result<&'static str> {
        let session = self.session(id)?;
        let r = session.lock();
        Ok(if !r.record["exitCode"].is_null() {
            "absent"
        } else if r.handle.is_none() {
            "unknown"
        } else {
            "present"
        })
    }
    pub fn worker_budget_observation(&self, id: &str) -> Result<WorkerBudgetObservation> {
        let session = self.session(id)?;
        let r = session.lock();
        Ok(WorkerBudgetObservation {
            generation: r.record["generation"].as_u64().unwrap_or(1),
            canonical_turns: r.canonical_turns,
            token_count: r.replay.token_count(),
        })
    }
    pub fn active_worker_count(&self) -> usize {
        let sessions = self.sessions.read().values().cloned().collect::<Vec<_>>();
        sessions
            .into_iter()
            .filter(|s| {
                let r = s.lock();
                r.record["executionState"] == "active" && r.record["kind"] != "orchestrator"
            })
            .count()
    }
}
