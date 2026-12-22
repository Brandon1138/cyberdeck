use super::*;
use nix::sys::signal::Signal;

struct ResumeGuard(LiveSession);
impl Drop for ResumeGuard {
    fn drop(&mut self) {
        let mut r = self.0.lock();
        r.outgoing = false;
        r.resuming = false;
    }
}
fn active(message: &str) -> Error {
    Error::new("SESSION_ALREADY_ACTIVE", message)
}

impl SessionCore {
    pub fn tree(&self, id: &str) -> Result<Vec<Value>> {
        let mut list = vec![];
        let mut stack = vec![id.to_owned()];
        let mut seen = std::collections::HashSet::new();
        while let Some(next) = stack.pop() {
            if !seen.insert(next.clone()) {
                continue;
            }
            let record = match self.get(&next) {
                Err(_) if !list.is_empty() => continue,
                other => other?,
            };
            if let Some(children) = record["childIds"].as_array() {
                stack.extend(
                    children
                        .iter()
                        .rev()
                        .filter_map(Value::as_str)
                        .map(str::to_owned),
                );
            }
            list.push(record);
        }
        Ok(list)
    }
    pub fn tree_progress(&self, id: &str) -> Result<Value> {
        let tree = self.tree(id)?;
        let terminal = tree.iter().filter(|r| !r["exitCode"].is_null()).count();
        let active = tree
            .iter()
            .filter(|r| matches!(text(&r["executionState"]), "active" | "starting"))
            .count();
        Ok(
            json!({"rootSessionId":id,"rootKind":tree[0]["kind"].as_str().unwrap_or("worker"),
            "childCount":tree.len()-1,"total":tree.len(),"active":active,
            "stopping":tree.len().saturating_sub(active+terminal),"terminal":terminal}),
        )
    }
    pub async fn stop_tree(&self, id: &str) -> Result<Value> {
        let tree = self.tree(id)?;
        self.stop(id, false).await?;
        // A rejected Promise.all leaves sibling stops running. Dropping
        // the JoinHandles detaches them, including a stop parked at its put.
        let mut pending = tree
            .iter()
            .skip(1)
            .map(|child| {
                let core = self.owner();
                let id = text(&child["id"]).to_owned();
                tokio::spawn(async move { core.stop(&id, false).await })
            })
            .collect::<futures::stream::FuturesUnordered<_>>();
        while let Some(done) = futures::StreamExt::next(&mut pending).await {
            done.map_err(|e| internal(e.to_string()))??;
        }
        self.tree_progress(id)
    }
    async fn resident_hook(&self, id: &str, resume: bool) -> Result<()> {
        let control = self
            .feed()
            .and_then(|feed| feed.resident.get()?.upgrade())
            .ok_or_else(|| internal("STRIGOI_LIFECYCLE_UNAVAILABLE"))?;
        let id = id.to_owned();
        blocking(move || {
            let result = if resume {
                control.before_resume(&id)
            } else {
                control.before_stop(&id)
            };
            result.map_err(|e| {
                let code = match e.code.as_str() {
                    "STRIGOI_RESUME_REQUIRES_LIFECYCLE" => "STRIGOI_RESUME_REQUIRES_LIFECYCLE",
                    "STRIGOI_STALE_INCARNATION" => "STRIGOI_STALE_INCARNATION",
                    "STRIGOI_CORRUPT_STATE" => "STRIGOI_CORRUPT_STATE",
                    _ => "INTERNAL_ERROR",
                };
                Error::new(code, e.message)
            })
        })
        .await
    }

    pub async fn stop_resident(&self, id: &str) -> Result<()> {
        self.stop_session(id, false, true).await
    }
    pub(super) async fn stop_session(&self, id: &str, force: bool, resident: bool) -> Result<()> {
        let closing = self.closing.load(Ordering::Acquire);
        let force_generation = if force {
            let session = self.registry().session(id)?;
            let r = session.lock();
            if !r.terminal_finalizing && r.record["exitCode"].is_null() && !r.stop_requested {
                return Err(Error::new(
                    "SESSION_NOT_ACTIVE",
                    "Graceful stop must be requested before force",
                ));
            }
            Some(r.epoch)
        } else {
            None
        };
        if !closing && !resident {
            self.resident_hook(id, false).await?
        }
        if !force
            && self
                .execution
                .get()
                .is_some_and(|exec| exec.cancel_start(id))
        {
            return Ok(());
        }
        let session = self.registry().session(id)?;
        let (handle, persist) = {
            let mut r = session.lock();
            if r.terminal_finalizing {
                return Ok(());
            }
            if force {
                if !r.record["exitCode"].is_null() {
                    return Ok(());
                }
                if !r.stop_requested || force_generation != Some(r.epoch) {
                    return Err(Error::new(
                        "SESSION_NOT_ACTIVE",
                        "Stop target changed during lifecycle fencing",
                    ));
                }
                return r.runtime()?.kill(Some(Signal::SIGKILL));
            }
            let at = now();
            let handle = if !r.record["exitCode"].is_null() {
                if r.record["attentionState"] == "stopped" {
                    return Ok(());
                }
                None
            } else {
                if r.stop_requested
                    || !matches!(
                        text(&r.record["executionState"]),
                        "active" | "errored" | "failed"
                    )
                {
                    return Ok(());
                }
                let handle = r.runtime()?.clone();
                r.stop_requested = true;
                r.stop_requested_at = Some(at.clone());
                r.record["executionState"] = "cancelled".into();
                r.outcome_preserved = closing && r.record["attentionState"] == "done";
                self.registry().effects.discard_screen_turns(&mut r);
                Some(handle)
            };
            let persist = handle.is_none() || !r.outcome_preserved;
            if persist {
                r.record["attentionState"] = if handle.is_some() {
                    "stopping"
                } else {
                    "stopped"
                }
                .into();
                r.record["updatedAt"] = at.clone().into();
                r.record["meaningfulUpdatedAt"] = at.into();
            }
            (handle, persist)
        };
        if persist {
            self.registry().persist(&session).await?
        }
        let (label, data) = if let Some(handle) = handle {
            handle.kill(Some(Signal::SIGTERM))?;
            ("session stop requested", json!({"phase":"requested"}))
        } else {
            ("session stopped", json!({}))
        };
        self.registry()
            .event(id, "session.stopped", data.clone())
            .await?;
        self.registry()
            .transcript(id, "lifecycle", "broker", label, data)
            .await?;
        self.registry().update(id);
        Ok(())
    }

    pub(super) async fn resume_session(&self, id: &str) -> Result<Value> {
        let _owned = self.operations.read().await;
        if self.closing.load(Ordering::Acquire) {
            return Err(internal("Broker is shutting down"));
        }
        self.check_maintenance()?;
        let session = self.registry().session(id)?;
        if session.lock().record["kind"] == "orchestrator" {
            self.resident_hook(id, true).await?;
        }
        self.registry().effects.assert_may_consume(id)?;
        let (retry, exit_tail) = {
            let mut r = session.lock();
            if r.terminal_finalizing {
                return Err(active(
                    "Session exit is still finalizing its last durable turn",
                ));
            }
            if r.resuming {
                return Err(active("Session resume is already in progress"));
            }
            if r.deleting || r.inputs.cancelled {
                return Err(Error::new(
                    "SESSION_NOT_FOUND",
                    format!("Session {id} was not found"),
                ));
            }
            if matches!(text(&r.record["executionState"]), "active" | "starting")
                || r.stop_requested && r.record["exitCode"].is_null()
            {
                return Err(active("Session is already active"));
            }
            r.resuming = true;
            (r.recovery_failure.is_some(), r.exit_tail.clone())
        };
        let _resume = ResumeGuard(session.clone());
        let _exited = exit_tail.lock().await;
        if retry {
            self.assembly.retry_initial_instruction_recovery(id).await?
        }
        let draft = session.lock().record.clone();
        let adapter = self.registry().adapter(text(&draft["provider"]))?;
        adapter.validate_sandbox(&draft)?;
        let previous = self.registry().detach_for_resume(id)?;
        let epoch = session.lock().epoch;
        let barrier = async {
            self.registry().stop_pending_instructions(id)?;
            if !self
                .registry()
                .effects
                .stage(Stage::Drain, session.clone(), epoch)
                .await?
            {
                return Err(internal("INSTRUCTION_TARGET_RETIREMENT_FAILED"));
            }
            self.registry().retire_inputs(id).await?;
            let mut draft = session.lock().record.clone();
            if draft["executionState"] == "errored"
                && let Some(handle) = &previous
            {
                handle.kill(None)?
            }
            draft["generation"] = (draft["generation"].as_u64().unwrap_or(1) + 1).into();
            let tail = session.lock().launch_tail.clone();
            drop(tail.lock().await);
            let (plan, _) = self.plan(&adapter, &mut draft, None, false, true).await?;
            Ok::<_, Error>((adapter, draft, plan))
        }
        .await;
        let (adapter, mut draft, plan) = match barrier {
            Err(e) => {
                let mut r = session.lock();
                if r.is_current(epoch) && r.handle.is_none() {
                    r.handle = previous
                }
                return Err(e);
            }
            Ok(v) => v,
        };
        let mut launch = plan::resolved(&plan, true);
        let handle = self
            .assembly()
            .resume_session_runtime(&session, adapter.as_ref(), &mut draft, plan, previous)
            .await?;
        drop(_exited);
        self.reset_engine(id);
        {
            let mut r = session.lock();
            if !r.is_current(epoch) {
                let _ = handle.kill(None);
                return Err(active("Session is already active"));
            }
            let record = &mut r.record;
            record["pid"] = handle.pid().into();
            remove(record, "recoveryProcessGroup");
            if draft["executor"] != "orbstack-container"
                && let Some(group) = handle.recovery_process_group()
            {
                record["recoveryProcessGroup"] = group.into()
            }
            remove(record, "retirementObservation");
            for k in [
                "generation",
                "approvalMode",
                "codexActorMarker",
                "execution",
            ] {
                if let Some(v) = draft.get(k) {
                    record[k] = v.clone()
                }
            }
            record["executionState"] = "active".into();
            record["attachmentState"] = "detached".into();
            record["exitCode"] = Value::Null;
            record["updatedAt"] = now().into();
            remove(record, "attentionState");
            launch["resolvedAt"] = now().into();
            record["launchRecord"] = launch;
            remove(record, "termination");
            r.latest_result = None;
            r.gate = Default::default();
            r.reservation_floor = r.completed_turns;
            r.stall_since = tokio::time::Instant::now();
        }
        self.registry().adopt(id, handle.clone())?;
        self.begin_turns(&session, false);
        self.registry().update(id);
        self.registry()
            .event(
                id,
                "session.resumed",
                json!({"provider":draft["provider"],"model":draft["model"],"pid":handle.pid()}),
            )
            .await?;
        self.registry()
            .transcript(
                id,
                "lifecycle",
                "broker",
                "session resumed",
                json!({"pid":handle.pid()}),
            )
            .await?;
        self.registry().persist(&session).await?;
        self.registry()
            .bus
            .notify(SessionUpdate::DeliveryBoundary(id.into()));
        Ok(session.lock().record.clone())
    }

    pub async fn resident_retirement(&self, id: &str, generation: u64) -> Result<bool> {
        let Ok(session) = self.registry().session(id) else {
            return Ok(false);
        };
        let before = {
            let mut r = session.lock();
            if r.terminal_finalizing || r.resuming || r.record["generation"] != generation {
                return Ok(false);
            }
            let Some(status) = r.record["exitCode"].as_i64() else {
                return Ok(false);
            };
            if status == -1 {
                let pid = r.record["pid"].as_i64().unwrap_or(0);
                if r.handle.is_some()
                    || r.record["executor"] == "orbstack-container"
                    || pid <= 1
                    || r.record["recoveryProcessGroup"] != pid
                {
                    return Ok(false);
                }
                let prior = &r.record["retirementObservation"];
                if prior["generation"] != generation
                    || prior["pid"] != pid
                    || prior["processGroup"] != pid
                {
                    if !crate::runtime::retirement::host_process_group_absent(pid, pid) {
                        return Ok(false);
                    }
                    r.record["retirementObservation"] = json!({"generation":generation,"pid":pid,"processGroup":pid,"kind":"host-process-group-absent","observedAt":now()});
                }
            } else if status < 0
                || matches!(
                    text(&r.record["executionState"]),
                    "active" | "starting" | "errored"
                )
            {
                return Ok(false);
            }
            r.record.clone()
        };
        self.registry().persist(&session).await?;
        let r = session.lock();
        Ok(!r.resuming && !r.terminal_finalizing && !r.inputs.cancelled && r.record == before)
    }

    pub(crate) fn shutdown_blocking(&self) -> std::result::Result<(), BrokerError> {
        complete(self.shutdown()).map_err(|e| std::io::Error::other(e).into())
    }
    pub async fn shutdown(&self) -> Result<()> {
        self.closing.store(true, Ordering::Release);
        if let Some(feed) = self.feed() {
            feed.drain_flushes().await;
        }
        let _owned = self.operations.write().await;
        if let Some(service) = self.nvim.get() {
            service.stop();
            service.settled().await;
        }
        let mut live = vec![];
        for row in self.registry().list() {
            let id = text(&row["id"]);
            if let Ok(session) = self.registry().session(id) {
                let held = self.maintenance.lock().as_deref() == Some(id);
                if held && session.lock().handle.is_none() {
                    // There is no local owner to stop. Do not send an exit,
                    // cancel the durable generation, or wait for its provider.
                    continue;
                }
                if row["exitCode"].is_null() {
                    // A concurrent wait may already see a durable receipt
                    // while its preview and attention writes are in flight.
                    let publishing = {
                        let r = session.lock();
                        r.active()
                            && (r.gate.commit_poisoned == Some(false) || r.completed_turns > 0)
                    };
                    if publishing {
                        self.finish_committed_effects(id).await;
                    }
                    if session.lock().record["exitCode"].is_null() {
                        self.stop_session(id, false, true).await?
                    }
                }
                if session.lock().handle.is_some() {
                    live.push(session)
                }
            }
        }
        if !live.is_empty() {
            let drain = async {
                for session in live {
                    while session.lock().record["exitCode"].is_null() {
                        tokio::time::sleep(Duration::from_millis(10)).await
                    }
                    let tail = session.lock().exit_tail.clone();
                    drop(tail.lock().await);
                }
            };
            if tokio::time::timeout(Duration::from_secs(5), drain)
                .await
                .is_err()
            {
                return Err(internal("Session shutdown timed out waiting for exit"));
            }
        }
        self.drain_updates().await;
        Ok(())
    }
}
