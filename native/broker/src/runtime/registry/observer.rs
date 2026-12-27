use super::super::terminal::{TAIL_BYTES, fatal_termination};
use super::*;

#[derive(Clone)]
struct Adoption {
    epoch: u64,
    handle: std::sync::Weak<dyn SessionRuntime>,
}
impl Adoption {
    fn owns(&self, session: &RuntimeSession) -> bool {
        session.is_current(self.epoch)
            && session
                .handle
                .as_ref()
                .is_some_and(|handle| self.handle.ptr_eq(&Arc::downgrade(handle)))
    }
}

impl LiveRegistry {
    /// Freeze the outgoing handle before the lifecycle owner starts its resume
    /// barrier. Keep the subscription so a failed resume can restore ownership.
    pub fn detach_for_resume(&self, id: &str) -> Result<Option<RuntimeHandle>> {
        let session = self.session(id)?;
        let mut r = session.lock();
        r.settled()?;
        self.effects.freeze_screen_turns(&mut r);
        r.outgoing = true;
        r.cancel_timers();
        r.revision += 1;
        Ok(r.handle.take())
    }

    /// End the outgoing process's pending instructions, including any that
    /// have no durable target yet. The caller still awaits retire_inputs.
    pub fn stop_pending_instructions(&self, id: &str) -> Result<()> {
        let session = self.session(id)?;
        let (updates, released) = {
            let mut r = session.lock();
            (stop_pending(&mut r), std::mem::take(&mut r.delivery_held))
        };
        self.transitions(updates);
        if released {
            self.delivery_boundary(id)
        }
        Ok(())
    }

    /// Atomically withdraw every local path to this handle before the
    /// supervisor processes the release. Never manufacture an exit here.
    pub(crate) fn withdraw_resident(&self, id: &str, supervisor: u32) -> Result<RuntimeHandle> {
        let session = self.session(id)?;
        let mut r = session.lock();
        if !r.active()
            || r.stop_requested
            || r.resuming
            || r.deleting
            || r.controller.is_some()
            || !r.watchers.is_empty()
            || r.human_submissions != 0
            || r.admitting
            || r.outgoing
            || r.runtime()?.resident_supervisor() != Some(supervisor)
        {
            return Err(RegistryError::new(
                "SESSION_BUSY",
                "Resident is changing or attached",
            ));
        }
        r.cancel_timers();
        r.subscription = None;
        r.outgoing = true;
        r.epoch += 1;
        r.revision += 1;
        Ok(r.handle.take().expect("checked above"))
    }

    pub fn adopt(self: &Arc<Self>, id: &str, handle: RuntimeHandle) -> Result<u64> {
        let session = self.session(id)?;
        let mut r = session.lock();
        r.cancel_timers();
        if r.epoch != 0 || r.resuming {
            r.controller = None;
            r.watchers.clear();
            r.record["attachmentState"] = "detached".into();
            r.stop_requested = false;
            r.stop_requested_at = None;
            r.outcome_preserved = false;
        }
        r.epoch += 1;
        r.trust_answered = false;
        r.outgoing = false;
        r.revision += 1;
        r.admitting = false;
        r.contended = false;
        r.terminal_finalizing = false;
        r.native_activity = None;
        r.native_turn_settled = false;
        r.last_confirmed = None;
        r.gate.native_available = false;
        r.gate.native_refused = false;
        r.gate.observed_working = false;
        r.composer = Default::default();
        r.activity = Default::default();
        r.handle = Some(handle.clone());
        let epoch = r.epoch;
        let binding = Adoption {
            epoch,
            handle: Arc::downgrade(&handle),
        };
        let weak = Arc::downgrade(self);
        let target = Arc::downgrade(&session);
        let (prior, guard) = handle.subscribe(Arc::new(move |event| {
            let (Some(reg), Some(s)) = (weak.upgrade(), target.upgrade()) else {
                return;
            };
            match event {
                RuntimeEvent::Output(bytes) => reg.broadcast(&s, &binding, bytes),
                RuntimeEvent::Exit(exit) => reg.begin_exit(&s, binding.clone(), exit),
                RuntimeEvent::Failed(error) => {
                    let listeners = {
                        let mut r = s.lock();
                        if !binding.owns(&r) {
                            return;
                        }
                        let listeners = r.listeners();
                        if r.handle
                            .as_ref()
                            .is_some_and(|h| h.resident_supervisor().is_some() && !h.connected())
                        {
                            // Transport failure never authorizes a successor.
                            reg.effects.resident_link_lost(r.id());
                            r.cancel_timers();
                            r.subscription = None;
                            r.handle = None;
                            r.outgoing = true;
                            r.epoch += 1;
                            r.revision += 1;
                            r.controller = None;
                            r.watchers.clear();
                            r.attachment_state();
                        }
                        listeners
                    };
                    for sink in listeners {
                        sink(RuntimeEvent::Failed(error.clone()))
                    }
                }
            }
        }));
        r.subscription = Some(guard);
        r.published.reset(&prior);
        r.replay.reset(&String::from_utf8_lossy(&prior));
        r.readiness.reset();
        r.refresh();
        if r.headless() && !prior.is_empty() {
            self.effects.observe_output(&mut r, &prior);
            self.bus.schedule(id);
        }
        self.arm_startup(&session, &mut r);
        Ok(epoch)
    }

    fn broadcast(self: &Arc<Self>, session: &LiveSession, binding: &Adoption, chunk: Bytes) {
        let mut updates = vec![];
        let (id, sinks, failure, boundary) = {
            let mut r = session.lock();
            if !binding.owns(&r) || r.terminal_finalizing {
                return;
            }
            let id = r.id().to_owned();
            let now = timestamp();
            r.record["updatedAt"] = now.clone().into();
            r.published.append(&chunk);
            r.replay.append_bytes(&chunk);
            let mut failure = None;
            let sinks = r.listeners();
            if !r.headless() {
                r.revision += 1;
                let termination = if r.active() {
                    fatal_termination(&r.replay.stripped_tail(TAIL_BYTES), &now)
                } else {
                    None
                };
                if let Some(termination) = termination {
                    r.record["executionState"] = "errored".into();
                    r.record["termination"] = termination.clone();
                    r.record["attentionState"] = "failed".into();
                    r.record["meaningfulUpdatedAt"] = now.into();
                    r.activity = ProviderTerminalActivity::Unknown;
                    r.gate.observed_working = false;
                    r.latest_result = termination["detail"].as_str().map(str::to_owned);
                    self.effects.discard_screen_turns(&mut r);
                    updates.extend(stop_pending(&mut r));
                    r.cancel_timers();
                    let message = r
                        .latest_result
                        .as_deref()
                        .unwrap_or("Provider session failed");
                    failure = Some(RegistryError::new("SESSION_ERRORED", message));
                    r.controller = None;
                    r.watchers.clear();
                    r.attachment_state();
                    self.record_fault(session, binding.clone(), r.record.clone());
                } else if r.record["executionState"] != "errored" {
                    let starting = r.readiness.starting;
                    r.refresh();
                    if !r.suppress_turns
                        && !starting
                        && r.activity == ProviderTerminalActivity::Working
                    {
                        r.native_turn_settled = false;
                        r.gate.observed_working = true;
                        if !r.composer.occupied {
                            updates.extend(r.inputs.advance(&id, "submitted", None));
                            updates.extend(r.inputs.advance(&id, "acknowledged", None));
                        }
                    }
                }
            }
            self.effects.observe_output(&mut r, &chunk);
            let boundary = if failure.is_some() {
                std::mem::take(&mut r.delivery_held)
            } else {
                r.boundary()
            };
            (id, sinks, failure, boundary)
        };
        self.transitions(updates);
        if boundary {
            self.delivery_boundary(&id)
        }
        for sink in &sinks {
            sink(RuntimeEvent::Output(chunk.clone()))
        }
        if let Some(failure) = failure {
            for sink in sinks {
                sink(RuntimeEvent::Failed(failure.clone()))
            }
            self.update(&id);
        } else {
            self.bus.schedule(&id)
        }
    }

    fn record_fault(self: &Arc<Self>, session: &LiveSession, binding: Adoption, record: Value) {
        let reg = self.clone();
        let session = session.clone();
        tokio::spawn(async move {
            let id = record["id"].as_str().unwrap_or_default();
            let t = &record["termination"];
            let data = json!({"reason":t["reason"],"detail":t["detail"],"kind":t["kind"]});
            let mut event = data.clone();
            event["pid"] = record["pid"].clone();
            let _ = reg.event(id, "session.errored", event).await;
            let _ = reg
                .transcript(id, "lifecycle", "broker", "session errored", data)
                .await;
            if binding.owns(&session.lock()) {
                let _ = reg.persist(&session).await;
                let _ = reg.retire_generation(&session, binding.epoch).await;
            }
        });
    }

    fn begin_exit(self: &Arc<Self>, session: &LiveSession, binding: Adoption, exit: ProcessExit) {
        let epoch = binding.epoch;
        let (headless, settle, launch_tail, exit_tail) = {
            let mut r = session.lock();
            if !binding.owns(&r) || r.terminal_finalizing || !r.record["exitCode"].is_null() {
                return;
            }
            let settle = r.active()
                && !r.stop_requested
                && r.record["profile"] != "scout"
                && r.record.get("termination").is_none();
            // The input fence goes up synchronously, including while Scout finalization awaits output.
            r.terminal_finalizing = true;
            r.cancel_timers();
            self.effects.release_budget(&mut r);
            if settle {
                self.effects.freeze_screen_turns(&mut r);
            } else {
                self.effects.discard_screen_turns(&mut r);
            }
            (
                r.headless(),
                settle,
                r.launch_tail.clone(),
                r.exit_tail.clone(),
            )
        };
        let session = session.clone();
        let reg = self.clone();
        tokio::spawn(async move {
            let guard = exit_tail.lock_owned().await;
            if !binding.owns(&session.lock()) {
                return;
            }
            if headless
                && matches!(
                    reg.effects
                        .stage(Stage::ScoutExit(exit), session.clone(), epoch)
                        .await,
                    Ok(false)
                )
            {
                return;
            }
            if settle {
                let _ = reg
                    .effects
                    .stage(Stage::Terminal(exit), session.clone(), epoch)
                    .await;
            }
            let cleanup = launch_tail.lock_owned().await;
            let (record, sinks, updates, released) = {
                let mut r = session.lock();
                if !binding.owns(&r) {
                    return;
                }
                let updates = stop_pending(&mut r);
                let sinks = r.listeners();
                publish(&mut r, exit);
                reg.effects.finish_finalization(&mut r);
                r.terminal_finalizing = false;
                (
                    r.record.clone(),
                    sinks,
                    updates,
                    std::mem::take(&mut r.delivery_held),
                )
            };
            let id = record["id"].as_str().unwrap_or_default().to_owned();
            reg.transitions(updates);
            if released {
                reg.delivery_boundary(&id)
            }
            for sink in sinks {
                sink(RuntimeEvent::Exit(exit))
            }
            let data = json!({"exitCode":exit.exit_code,"signal":exit.signal});
            let mut event = data.clone();
            if let Some(t) = record.get("termination") {
                event["termination"] = t.clone()
            }
            reg.update(&id);
            let retire = reg.retire_generation(&session, epoch);
            let artifacts = async {
                let _ = reg
                    .cleanup_launch_artifacts(&record, "session-exited")
                    .await;
                drop(cleanup);
            };
            let persist = reg.effects.apply(Effect::Persist(record.clone()));
            let (_, _, saved, _, _) = tokio::join!(
                reg.event(&id, "session.exited", event),
                reg.transcript(&id, "lifecycle", "broker", "session exited", data),
                persist,
                artifacts,
                retire
            );
            drop(guard);
            if saved.is_ok() {
                let _ = reg.effects.apply(Effect::SweepRetention).await;
            }
        });
    }
}
fn stop_pending(r: &mut RuntimeSession) -> Vec<InstructionStateUpdate> {
    let id = r.id().to_owned();
    let uncertain = r.gate.commit_poisoned.is_some()
        || r.reservation_floor > r.completed_turns
        || r.gate.captured > r.completed_turns;
    let updates = if uncertain {
        vec![]
    } else {
        r.inputs.stop_pending(&id)
    };
    r.inputs.retiring = !r.inputs.pending(r.completed_turns).is_empty();
    updates
}
fn publish(r: &mut RuntimeSession, exit: ProcessExit) {
    let scout = r.record["scout"]["terminalState"].as_str();
    let failed = r.record.get("termination").is_some() || r.record["executionState"] == "errored";
    let done = r.completed_turns > 0 && r.record["attentionState"] == "done";
    let (state, attention) = if scout == Some("complete") {
        ("exited", Some("done"))
    } else if scout == Some("budget_exhausted") {
        ("cancelled", Some("stopped"))
    } else if failed {
        ("failed", Some("failed"))
    } else if r.stop_requested {
        (
            "cancelled",
            Some(if r.outcome_preserved {
                "done"
            } else {
                "stopped"
            }),
        )
    } else if scout == Some("failed") || exit.exit_code != 0 {
        ("failed", Some("failed"))
    } else {
        ("exited", done.then_some("done"))
    };
    r.record["executionState"] = state.into();
    r.record["exitCode"] = exit.exit_code.into();
    if r.record.get("initialInstructionId").is_some()
        && r.canonical_turns == 0
        && !r.stop_requested
        && r.record.get("termination").is_none()
    {
        let signal = exit
            .signal
            .filter(|&s| s != 0)
            .map(|s| format!(", signal {s}"))
            .unwrap_or_default();
        let reason = format!(
            "Provider exited before its first canonical turn (exit {}{signal})",
            exit.exit_code
        );
        let latest = r
            .latest_result
            .as_deref()
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let detail = if latest.is_empty() {
            "The native provider process closed before brief consumption was confirmed; the exit cause is unknown".into()
        } else {
            crate::jsjson::utf16_slice(&latest, -240, None)
        };
        r.record["termination"] =
            json!({"kind":"startup-exit","reason":reason,"detail":detail,"at":timestamp()});
    }
    r.controller = None;
    r.watchers.clear();
    r.attachment_state();
    if let Some(value) = attention {
        r.record["attentionState"] = value.into()
    } else if let Some(obj) = r.record.as_object_mut() {
        obj.shift_remove("attentionState");
    }
    r.record["meaningfulUpdatedAt"] = r.record["updatedAt"].clone();
    if r.record["termination"]["kind"] == "startup-exit" {
        r.record["attentionState"] = "failed".into()
    }
}
