//! Only output invalidations use the frame timer. Never delay bytes or material transitions.
use super::contract::{SessionUpdate, Subscription};
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use std::{sync::Arc, time::Duration};

pub const SESSION_UPDATE_FLUSH_MS: u64 = 16;
pub const PREVIEW_STORAGE_LIMIT: usize = 600;
type Listener = Arc<dyn Fn(&SessionUpdate) + Send + Sync>;
#[derive(Default)]
struct State {
    listeners: IndexMap<u64, Listener>,
    pending: IndexSet<String>,
    armed: bool,
    next: u64,
}
#[derive(Clone, Default)]
pub struct SessionUpdateBus(Arc<Mutex<State>>);
impl SessionUpdateBus {
    pub fn subscribe(
        &self,
        listener: impl Fn(&SessionUpdate) + Send + Sync + 'static,
    ) -> Subscription {
        let mut state = self.0.lock();
        let id = state.next;
        state.next += 1;
        state.listeners.insert(id, Arc::new(listener));
        let weak = Arc::downgrade(&self.0);
        Subscription::new(move || {
            if let Some(bus) = weak.upgrade() {
                bus.lock().listeners.shift_remove(&id);
            }
        })
    }
    pub fn notify(&self, event: SessionUpdate) {
        let listeners = {
            let mut state = self.0.lock();
            if let SessionUpdate::Session(id) = &event {
                state.pending.shift_remove(id);
            }
            state.listeners.values().cloned().collect::<Vec<_>>()
        };
        for listener in listeners {
            listener(&event)
        }
    }
    pub fn schedule(&self, id: &str) {
        let mut state = self.0.lock();
        if !state.pending.contains(id) {
            state.pending.insert(id.into());
        }
        if state.armed {
            return;
        }
        state.armed = true;
        let weak = Arc::downgrade(&self.0);
        let timer = tokio::time::sleep(Duration::from_millis(SESSION_UPDATE_FLUSH_MS));
        tokio::spawn(async move {
            timer.await;
            if let Some(bus) = weak.upgrade() {
                let (pending, listeners) = {
                    let mut state = bus.lock();
                    state.armed = false;
                    (
                        std::mem::take(&mut state.pending),
                        state.listeners.values().cloned().collect::<Vec<_>>(),
                    )
                };
                for id in pending {
                    let event = SessionUpdate::Session(id);
                    for listener in &listeners {
                        listener(&event)
                    }
                }
            }
        });
    }
}
