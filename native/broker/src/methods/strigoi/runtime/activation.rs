//! Run the borrowed authority callbacks on the lifecycle's blocking worker.
//! The launch future itself may yield during any setup or durability step.
use super::*;
use crate::runtime::contract::{
    Instruction, InstructionAdmission, LaunchHooks, ProviderLaunchSpec, RuntimeHandle, Stage, Task,
};
use tokio::sync::{mpsc, oneshot};

enum Step {
    Record(u64, oneshot::Sender<crate::runtime::Result<()>>),
    Spawn(
        ProviderLaunchSpec,
        usize,
        oneshot::Sender<crate::runtime::Result<RuntimeHandle>>,
    ),
}
struct Hook(mpsc::Sender<Step>);
fn cancelled() -> RegistryError {
    RegistryError::new("STRIGOI_LAUNCH_CANCELLED", "STRIGOI_LAUNCH_CANCELLED")
}
fn denied(e: RpcError) -> RegistryError {
    RegistryError::new("STRIGOI_RESERVATION_UNAUTHORIZED", e.message)
}
impl LaunchHooks for Hook {
    fn before_spawn<'a>(&'a self, draft: &'a Value) -> Task<'a> {
        Box::pin(async move {
            let generation = draft["generation"].as_u64().ok_or_else(cancelled)?;
            let (send, receive) = oneshot::channel();
            self.0
                .send(Step::Record(generation, send))
                .await
                .map_err(|_| cancelled())?;
            receive.await.map_err(|_| cancelled())?
        })
    }

    fn reserved_host(
        &self,
        spec: &ProviderLaunchSpec,
        limit: usize,
    ) -> Option<Task<'_, RuntimeHandle>> {
        let spec = spec.clone();
        Some(Box::pin(async move {
            let (send, receive) = oneshot::channel();
            self.0
                .send(Step::Spawn(spec, limit, send))
                .await
                .map_err(|_| cancelled())?;
            receive.await.map_err(|_| cancelled())?
        }))
    }
}

pub(super) fn start(
    core: &SessionCore,
    request: Value,
    reservation: LaunchReservation,
    resident: &Value,
    record: &dyn Fn(u64) -> Result<()>,
    activate: &Activation<'_>,
) -> Result<()> {
    let session = uuid::Uuid::parse_str(&reservation.session_id).map_err(internal)?;
    let mut assigned = None;
    let (send, mut steps) = mpsc::channel(1);
    let mut launch = core.start(
        request,
        None,
        None,
        Some(reservation),
        Some(Arc::new(Hook(send))),
    );
    futures::executor::block_on(async {
        loop {
            tokio::select! {
                result = &mut launch => return result.map(drop).map_err(rpc),
                Some(step) = steps.recv() => match step {
                    Step::Record(generation, reply) => {
                        let result=record(generation).map_err(denied);
                        if result.is_ok() { assigned = Some(generation); }
                        let _ = reply.send(result);
                    }
                    Step::Spawn(spec, limit, reply) => {
                        let mut spawned = None;
                        let admitted = activate(&mut || {
                            if spawned.is_some() {
                                return Err(code("STRIGOI_RESERVATION_ALREADY_CLAIMED"));
                            }
                            use crate::runtime::process::resident::{self, Identity};
                            let identity = Identity {
                                session,
                                incarnation: num(&resident["incarnation"]),
                                generation: assigned.take().ok_or_else(||code("STRIGOI_RESERVATION_UNAUTHORIZED"))?,
                            };
                            spawned = Some(resident::launch(core.resident_root(), &core.resident_socket, identity, &spec, limit));
                            Ok(())
                        });
                        // Never let an acknowledgement failure erase proof of a launch.
                        let result = spawned.unwrap_or_else(|| Err(admitted.err().map_or_else(cancelled, denied)));
                        if let Err(Ok(handle)) = reply.send(result) {
                            let _ = handle.kill(None);
                        }
                    }
                }
            }
        }
    })
}

// The ordinary queue's custody check does not apply to a succession turn.
// A verifier may only press Enter again while this same attempt is current.
#[derive(Clone)]
struct Attempt {
    subscription: Weak<()>,
    revision: u64,
    epoch: u64,
    owner: Weak<Control>,
    who: Value,
    transition: String,
    field: &'static str,
    instruction: String,
}
impl Attempt {
    fn valid(&self, c: &Control) -> Result<bool> {
        let state = c.read()?;
        let t = &state["transition"];
        let follow_up = self.field == "continuation";
        let attempt = if follow_up {
            &t["foregroundAdoption"]["continuation"]
        } else {
            &t[self.field]
        };
        // A continuation's only permitted revision change is the durable
        // render receipt. Never press Enter on an uncertain submission.
        let eligible = if follow_up {
            c.permits(self.epoch)
                && num(&state["revision"]) == self.revision + 1
                && attempt["status"] == "rendered"
                && c.continuation_authorized(&state)?
        } else {
            num(&state["revision"]) == self.revision && attempt["outcome"] == "unknown"
        };
        Ok(self.subscription.upgrade().is_some()
            && eligible
            && state["desired"] == "enabled"
            && state.get("hold").is_none()
            && identity(&state) == self.who
            && t["id"] == self.transition
            && attempt["id"] == self.instruction
            && c.now() < lifecycle::at(&attempt["startedAt"]).saturating_add(120_000)
            && c.successor_available(&self.who)?)
    }
}
impl InstructionAdmission for Attempt {
    fn acquire(&self) -> Task<'_, Box<dyn Send>> {
        let attempt = self.clone();
        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            crate::server::writers::spawn(move || {
                if let Some(owner) = attempt.owner.upgrade() {
                    owner.store.with_authority(|| {
                        if attempt.valid(&owner) == Ok(true) {
                            let (guard, released) = std::sync::mpsc::sync_channel::<()>(0);
                            if tx.send(guard).is_ok() {
                                let _ = released.recv();
                            }
                        }
                    })
                }
            });
            let guard = rx.await.map_err(|_| {
                RegistryError::new("STRIGOI_SUBMISSION_FENCED", "STRIGOI_SUBMISSION_FENCED")
            })?;
            Ok(Box::new(guard) as Box<dyn Send>)
        })
    }
}

pub(super) fn submit(
    live: &Live,
    who: &Value,
    id: &str,
    message: String,
    activate: &Activation<'_>,
) -> Result<bool> {
    let owner = live.control()?;
    let state = owner.read()?;
    let transition = &state["transition"];
    let (kind, field) = if transition["checkpointTurn"]["id"] == id {
        ("checkpoint", "checkpointTurn")
    } else if transition["adoptionTurn"]["id"] == id {
        ("adoption", "adoptionTurn")
    } else if transition["foregroundAdoption"]["continuation"]["id"] == id
        && transition["foregroundAdoption"]["continuation"]["status"] == "unknown"
        && transition["phase"] == "complete"
    {
        ("continuation", "continuation")
    } else {
        return Err(code("STRIGOI_SUBMISSION_FENCED"));
    };
    let input = Instruction {
        message,
        source: "broker",
        metadata: json!({"successionKind":kind,"generation":who["generation"]}),
        instruction_id: Some(id.to_owned()),
        admission: Some(Arc::new(Attempt {
            subscription: live.subscription.lock().clone(),
            revision: num(&state["revision"]),
            epoch: owner.lifecycle.epoch(),
            owner: Arc::downgrade(&owner),
            who: who.clone(),
            transition: text(&transition["id"]).into(),
            field,
            instruction: id.into(),
        })),
    };
    let registry = live.core.registry();
    let target = text(&who["sessionId"]);
    let session = registry.session(target).map_err(rpc)?;
    let (epoch, revision, restore) = {
        let r = session.lock();
        if r.record["generation"] != who["generation"] {
            return Err(code("STRIGOI_STALE_INCARNATION"));
        }
        (r.epoch, r.revision, r.restore_required)
    };
    for stage in [Stage::Capture, Stage::Restore, Stage::Reconcile] {
        if stage == Stage::Restore && !restore {
            continue;
        }
        if !futures::executor::block_on(registry.effects.stage(stage, session.clone(), epoch))
            .map_err(rpc)?
        {
            return Ok(false);
        }
    }
    let mut rendered = None;
    activate(&mut || {
        if rendered.is_some() || !session.lock().is_current(epoch) {
            return Err(code("STRIGOI_SUBMISSION_FENCED"));
        }
        rendered = Some(registry.render_preflighted(target, &input, epoch, revision, true));
        Ok(())
    })?;
    let (delivery, bytes) = match rendered.ok_or_else(|| code("STRIGOI_SUBMISSION_FENCED"))? {
        Err(err) if err.instruction_refused => return Ok(false),
        Err(err) => return Err(rpc(err)),
        Ok((d, _)) if d.state != "rendered" => return Ok(false),
        Ok(result) => result,
    };
    // A failure from here on must stay uncertain. No retry or termination
    // receipt may be inferred from a transport or persistence error.
    let mut data = input.metadata;
    data["instructionState"] = "rendered".into();
    data["expectedTurn"] = delivery.expected_turn.into();
    data["renderedAt"] = delivery.at.into();
    data["instructionId"] = id.into();
    futures::executor::block_on(async {
        registry
            .transcript(target, "instruction", "broker", &input.message, data)
            .await?;
        registry.persist(&session).await?;
        registry
            .event(
                target,
                "session.input",
                json!({"bytes":bytes,"source":"broker"}),
            )
            .await
    })
    .map_err(rpc)?;
    Ok(true)
}
