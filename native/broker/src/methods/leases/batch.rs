//! Coalesce already queued mutations under one uninterrupted SQLite lock.
//! Each RPC still takes its own registry snapshot, fsyncs each transaction,
//! and does its post-commit delivery after the lock is released.
use super::*;
use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};

const MAX_BATCH: usize = 32;

pub(super) type Queue = Mutex<VecDeque<Request>>;

pub(super) struct Request {
    name: String,
    params: Arc<Document>,
    reply: SyncSender<MethodResult>,
}

impl Service {
    pub(super) fn enqueue(&self, name: &str, params: Arc<Document>) -> Receiver<MethodResult> {
        let (reply, result) = mpsc::sync_channel(1);
        self.queue.lock().push_back(Request {
            name: name.into(),
            params,
            reply,
        });
        result
    }

    pub(super) fn resolve(&self, result: Receiver<MethodResult>) -> MethodResult {
        let gate = store::attention::authority(&self.shared.ctx.state_dir).map_err(store_error)?;
        loop {
            let _owner = gate.lock();
            let mut local = self.local.lock();
            // The previous lock holder may have completed this request. Only
            // receive under this mutex so delivery cannot precede lock release.
            match result.try_recv() {
                Ok(reply) => return reply,
                Err(TryRecvError::Disconnected) => {
                    return Err(internal("Coordination writer stopped"));
                }
                Err(TryRecvError::Empty) => {}
            }
            let Some(first) = self.queue.lock().pop_front() else {
                return Err(internal("Missing coordination request"));
            };
            let selected = self.shared.coordination.locked(
                &self.shared.ctx.state_dir,
                &self.shared,
                |journal| {
                    let first_reply = self.decide(&first, journal, &mut local);
                    for _ in 1..MAX_BATCH {
                        if self.queue.lock().is_empty() || !journal.can_continue() {
                            break;
                        }
                        let Some(next) = self.queue.lock().pop_front() else {
                            break;
                        };
                        let reply = self.decide(&next, journal, &mut local);
                        let _ = next.reply.send(reply);
                    }
                    Ok(first_reply)
                },
            );
            let reply = selected.unwrap_or_else(|e| Err(journal_error(e)));
            let effects = std::mem::take(&mut local.effects);
            drop(local);
            // Readers in the producer may take the publication barrier. Release
            // SQLite first, keeping writer order through the final callbacks.
            observers::publish(&self.shared, effects);
            let _ = first.reply.send(reply);
        }
    }

    fn decide(
        &self,
        request: &Request,
        journal: &mut Journal<'_>,
        local: &mut Local,
    ) -> MethodResult {
        let records = self.hooks.records(&self.pages)?;
        let cx = &mut self.context(journal, local, records);
        let p = &request.params;
        let name = request.name.as_str();
        if matches!(name, LEASE | EVENTS) {
            cx.admit(text(&p["actorSessionId"]))?;
        }
        match name {
            LEASE => control::lease(cx, p),
            SUBMIT => event::submit(cx, p),
            HANDOFF => handoff::transfer(cx, p),
            EVENTS => handoff::acknowledge(cx, p),
            _ => unreachable!(),
        }
    }
}
