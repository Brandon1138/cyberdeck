//! Feed owns the synchronous binding and mutation gate. Reconcile off that
//! gate, then re-enter through the original queue, checking both the route
//! and the exact observed generation before a single composer write.
use super::*;
use crate::methods::notify::{Render, Runtime};
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct LiveFeed {
    pub(super) owner: OnceLock<Weak<SessionCore>>,
    pending: Arc<Mutex<HashSet<String>>>,
}

// Coalesce only asynchronous preparation. Once the queue has fenced
// the attempt, an acknowledgment can advance it to the next instruction
// even while the preceding catalog put is still in progress.
struct Preparing {
    pending: Arc<Mutex<HashSet<String>>>,
    target: String,
}
impl Drop for Preparing {
    fn drop(&mut self) {
        self.pending.lock().remove(&self.target);
    }
}

impl LiveFeed {
    fn core(&self) -> Option<Arc<SessionCore>> {
        self.owner.get()?.upgrade()
    }
    fn session(&self, id: &str) -> Option<LiveSession> {
        self.core()?.registry().session(id).ok()
    }
    async fn prepare(core: &SessionCore, id: &str) -> Result<(u64, u64, bool)> {
        let session = core.registry().session(id)?;
        let (epoch, revision, held) = {
            let r = session.lock();
            (r.epoch, r.revision, r.delivery_hold().is_some())
        };
        if !held {
            for stage in [Stage::Capture, Stage::Reconcile] {
                if !core.stage(stage, session.clone(), epoch).await? {
                    return Err(internal("Preflight unsettled"));
                }
            }
        }
        let r = session.lock();
        // An existing hold bypasses the async work, never the hold itself.
        if !r.is_current(epoch) || r.revision != revision || held && r.delivery_hold().is_none() {
            return Err(internal("Observation changed"));
        }
        Ok((epoch, revision, !held))
    }
}
impl Runtime for LiveFeed {
    fn recovered_session(&self, id: &str) -> bool {
        self.session(id).is_none_or(|s| s.lock().handle.is_none())
    }
    fn turns_before_input(&self, id: &str) -> u64 {
        self.session(id).map_or(0, |s| s.lock().turns_before_input)
    }
    fn token_count(&self, id: &str) -> Option<u64> {
        self.session(id)?.lock().replay.token_count()
    }
    fn wait_snapshot(&self, id: &str, turn: u64, limit: usize) -> Option<Value> {
        let core = self.core()?;
        core.live_scout_result(id, turn, limit)
    }
    fn live_result(&self, id: &str) -> Option<String> {
        let session = self.session(id)?;
        let r = session.lock();
        r.latest_result.clone().or_else(|| {
            r.handle
                .as_ref()
                .map(|_| crate::runtime::terminal::frame_fallback_result(&r.replay.frame_text()))
        })
    }
    fn worker_truth(&self, id: &str) -> Option<Value> {
        if self.recovered_session(id) {
            return None;
        }
        self.core()?.worker_truth(id).ok()
    }
    fn verify(&self, id: &str, instruction: &str) {
        if let Some(core) = self.core() {
            let _ = core
                .registry()
                .verify_instruction_submission(id, instruction);
        }
    }
    fn recovery_pending(&self, id: &str) -> bool {
        self.session(id)
            .is_some_and(|s| s.lock().recovery_failure.is_some())
    }
    fn stopping(&self, id: &str) -> bool {
        self.session(id).is_some_and(|s| s.lock().stop_requested)
    }
    fn preflight(&self, record: &Value) -> Option<Value> {
        let id = text(&record["targetSessionId"]).to_owned();
        let instruction = text(&record["id"]).to_owned();
        let hold = || {
            Some(json!(InstructionDelivery::held(
                "completion-reconcile-pending"
            )))
        };
        let Some(core) = self.core() else {
            return hold();
        };
        if core.closing.load(Ordering::Acquire) || tokio::runtime::Handle::try_current().is_err() {
            return hold();
        }
        if !self.pending.lock().insert(id.clone()) {
            return hold();
        }
        let mut preparing = Some(Preparing {
            pending: self.pending.clone(),
            target: id.clone(),
        });
        tokio::spawn(async move {
            let _op = core.operations.read().await;
            if !core.closing.load(Ordering::Acquire) {
                if let Ok(token) = Self::prepare(&core, &id).await {
                    if let Some(feed) = core.feed().cloned() {
                        let target = id.clone();
                        let owner = core.clone();
                        let _ = writers::spawn(move || {
                            feed.flush_prepared(&target, &instruction, |record, source| {
                                drop(preparing.take());
                                owner
                                    .render_feed(&target, record, source, token)
                                    .map_err(|e| {
                                        if e.code == "WAKE_HELD" {
                                            RpcError::new(&e.message, &e.message)
                                        } else {
                                            rpc(e)
                                        }
                                    })
                            })
                        })
                        .await;
                    }
                } else if let Ok(session) = core.registry().session(&id) {
                    session.lock().delivery_held = true;
                }
            }
        });
        hold()
    }
}

// Re-acquire the durable, generation-specific authority for an Enter retry.
// The blocking worker owns the guards. Dropping the sender, even on task
// cancellation, releases it without moving any mutex guard across an await.
struct Retry {
    feed: Weak<Feed>,
    id: String,
    instruction: String,
    generation: u64,
}
impl InstructionAdmission for Retry {
    fn acquire(&self) -> Task<'_, Box<dyn Send>> {
        Box::pin(async move {
            let feed = self.feed.upgrade().ok_or_else(|| internal("Feed closed"))?;
            let (send, recv) = tokio::sync::oneshot::channel();
            let (id, instruction, generation) =
                (self.id.clone(), self.instruction.clone(), self.generation);
            let task = writers::spawn(move || {
                feed.retry_admitted(&id, &instruction, generation, || {
                    let (guard, done) = std::sync::mpsc::sync_channel::<()>(0);
                    if send.send(guard).is_ok() {
                        let _ = done.recv();
                    }
                })
            });
            match recv.await {
                Ok(guard) => Ok(Box::new(guard) as Box<dyn Send>),
                Err(_) => match task.await {
                    Ok(Err(e)) if e.code == "WAKE_HELD" => Err(Error::new("WAKE_HELD", e.message)),
                    _ => Err(internal("Instruction retry refused")),
                },
            }
        })
    }
}

impl SessionCore {
    fn render_feed(
        &self,
        id: &str,
        record: &Value,
        source: &str,
        (epoch, revision, permitted): (u64, u64, bool),
    ) -> Result<Render> {
        if self.closing.load(Ordering::Acquire) {
            return Ok(Render::Held(json!(InstructionDelivery::held(
                "worker-terminal"
            ))));
        }
        let source = match source {
            "broker" => "broker",
            "worker" => "worker",
            _ => "orchestrator",
        };
        let instruction = text(&record["id"]).to_owned();
        let actor = &record["actorSessionId"];
        let mut metadata = json!({"actorSessionId":actor,"senderSessionId":record.get("senderSessionId").unwrap_or(actor),
            "messageId":record["messageId"],"workflowRunId":record["workflowRunId"],"brokerOwned":record["brokerOwned"]==true});
        if let Some(kind) = record.get("submissionKind") {
            metadata["submissionKind"] = kind.clone()
        }
        let session = self.registry().session(id)?;
        let generation = session.lock().record["generation"].as_u64().unwrap_or(1);
        let input = Instruction {
            message: text(&record["message"]).to_owned(),
            source,
            metadata,
            instruction_id: Some(instruction.clone()),
            admission: self.feed().map(|feed| {
                Arc::new(Retry {
                    feed: Arc::downgrade(feed),
                    id: id.into(),
                    instruction: instruction.clone(),
                    generation,
                }) as Arc<dyn InstructionAdmission>
            }),
        };
        let (delivery, bytes) = self
            .registry()
            .render_preflighted(id, &input, epoch, revision, permitted)?;
        let mut event = json!({"bytes":bytes,"source":source});
        let transcript = if let Some(reason) = delivery.hold {
            let terminal = reason == "worker-terminal";
            let mut data = json!({"instructionState":delivery.state,"holdReason":reason});
            if terminal {
                data["executionState"] = session.lock().record["executionState"].clone();
            } else {
                data["detail"] = delivery.detail.into();
                event["held"] = reason.into();
                event["detail"] = delivery.detail.into();
            }
            data["source"] = source.into();
            data["instructionId"] = instruction.into();
            json!({"sessionId":id,"kind":"lifecycle","source":"broker","text":if terminal{"instruction undelivered"}else{"instruction held"},"data":data})
        } else {
            let mut data = input.metadata;
            data["instructionState"] = "rendered".into();
            data["expectedTurn"] = delivery.expected_turn.into();
            data["renderedAt"] = delivery.at.clone().into();
            data["instructionId"] = instruction.into();
            json!({"sessionId":id,"kind":"instruction","source":source,"text":input.message,"data":data})
        };
        self.append(&transcript).map_err(store_err)?;
        if delivery.hold.is_none() {
            let core = self.owner();
            let id = id.to_owned();
            return Ok(Render::Written(Box::new(move || {
                let record = {
                    let r = session.lock();
                    if !r.is_current(epoch) || r.deleting {
                        return Err(rpc(internal("Delivery generation changed after render")));
                    }
                    r.record.clone()
                };
                if !core.persist_current(&record).map_err(rpc)? {
                    return Err(rpc(internal("Delivery generation was superseded")));
                }
                core.effect(Effect::Event(json!({"id":Uuid::new_v4().to_string(),"type":"session.input","sessionId":id,"occurredAt":now(),"data":event}))).map_err(rpc)?;
                Ok(json!(delivery))
            })));
        }
        if delivery.hold != Some("worker-terminal") {
            self.effect(Effect::Event(json!({"id":Uuid::new_v4().to_string(),"type":"session.input","sessionId":id,"occurredAt":now(),"data":event})))?;
        }
        Ok(Render::Held(json!(delivery)))
    }
}
