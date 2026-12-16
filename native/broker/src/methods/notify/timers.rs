//! Coalescing and review timers are opt-in at writable startup. Dropping
//! or stopping the feed invalidates even already-dispatched blocking work.
use super::*;
use std::{sync::Weak, time::Duration};
use tokio::{runtime::Handle, task::JoinHandle};

struct Alarm {
    id: u64,
    task: JoinHandle<()>,
}
impl Drop for Alarm {
    fn drop(&mut self) {
        self.task.abort();
    }
}
#[derive(Default)]
pub(super) struct Timers {
    owner: Option<(Weak<Feed>, Handle)>,
    pending: HashMap<(String, bool), Alarm>,
    next: u64,
    wakes: indexmap::IndexMap<String, Value>,
}

impl Feed {
    /// Call on the blocking executor under the broker lifetime lock, after
    /// launch recovery, before pending instruction recovery and serving RPCs.
    pub fn start(self: &Arc<Self>, handle: Handle) -> Result<()> {
        self.serialized(|| {
            if self.timers.lock().owner.is_some() {
                return Ok(());
            }
            self.timers.lock().owner = Some((Arc::downgrade(self), handle));
            if let Err(e) = self.recover() {
                self.stop()?;
                return Err(e);
            }
            Ok(())
        })
    }

    pub fn stop(&self) -> Result<()> {
        self.serialized(|| {
            let mut timers = self.timers.lock();
            timers.owner = None;
            timers.pending.clear();
            timers.wakes.clear();
            self.active.lock().clear();
            *self.producer.lock() = settlement::State::default();
            self.windows.lock().clear();
            Ok(())
        })
    }

    pub(super) fn note_wake(&self, row: &Value) -> bool {
        let mut timers = self.timers.lock();
        let state = select(
            row,
            &[
                "status",
                "holdReason",
                "expectedTurn",
                "renderedAt",
                "submittedAt",
                "completedAt",
            ],
        );
        let previous = timers
            .wakes
            .insert(text(&row["id"]).to_owned(), state.clone());
        if timers.wakes.len() > 4096 {
            timers.wakes.shift_remove_index(0);
        }
        previous.as_ref() != Some(&state)
    }
    pub(super) fn announce(&self, cid: &str) {
        self.runtime.changed(cid);
        if self.timers.lock().owner.is_none() {
            return;
        }
        if let Ok(inbox) = self.inbox() {
            self.alarm(cid, false, Some(num(&inbox.policy(cid)["coalesceMs"])));
        }
    }
    // The issuing transaction already has the committed policy. Do not
    // replay the whole notification journal again just to compute a delay.
    pub(super) fn inbox_changed(&self, inbox: &Inbox, cid: &str) {
        self.runtime.changed(cid);
        self.alarm(cid, false, Some(num(&inbox.policy(cid)["coalesceMs"])));
    }
    pub(super) fn set_deadline(&self, cid: &str, at: Option<i64>) {
        self.runtime.deadline(cid, at);
        let now = millis(&json!(self.now()));
        let delay = at
            .filter(|at| *at > now)
            .map(|at| (at - now).min(i32::MAX as i64) as u64);
        self.alarm(cid, true, delay);
    }
    fn alarm(&self, cid: &str, deadline: bool, delay: Option<u64>) {
        let key = (cid.to_owned(), deadline);
        let mut timers = self.timers.lock();
        let Some((weak, handle)) = timers.owner.clone() else {
            return;
        };
        if deadline {
            timers.pending.remove(&key);
        }
        let Some(ms) = delay else { return };
        if timers.pending.contains_key(&key) {
            return;
        }
        timers.next = timers.next.wrapping_add(1);
        let id = timers.next;
        let controller = cid.to_owned();
        let task = handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let Some(feed) = weak.upgrade() else { return };
            let _ = crate::server::writers::spawn(move || {
                let result = feed.serialized(|| {
                    {
                        let mut timer = feed.timers.lock();
                        let key = (controller.clone(), deadline);
                        if !timer.pending.get(&key).is_some_and(|t| t.id == id) {
                            return Ok(());
                        }
                        timer.pending.remove(&key);
                    }
                    if records::get(feed.root(), &controller)
                        .map_err(store_error)?
                        .is_some()
                    {
                        feed.schedule(&controller)
                    } else {
                        feed.idle_wake(&controller)
                    }
                });
                if let Err(error) = result {
                    tracing::warn!(code=%error.code,"Notification scheduling held");
                }
            })
            .await;
        });
        timers.pending.insert(key, Alarm { id, task });
    }
}
