use super::*;
use parking_lot::Mutex;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};
use tokio::{
    runtime::Handle,
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
};

pub type Listener = Arc<dyn Fn(&str) + Send + Sync>;
pub type Unsubscribe = Box<dyn FnOnce() + Send>;
// The listener only schedules work. Do not read the session store from a reactor thread.
pub trait SessionLookupPort: Send + Sync {
    fn get(&self, session_id: &str) -> Result<Value>;
    fn on_session_update(&self, listener: Listener) -> Unsubscribe;
}
enum Work {
    Check(String),
    Release(Value, String, OwnedSemaphorePermit),
}
#[derive(Default)]
struct State {
    bindings: HashMap<String, Value>,
    scheduled: HashSet<String>,
    queue: VecDeque<Work>,
    draining: bool,
    generation: u64,
}
struct Inner {
    sessions: Arc<dyn SessionLookupPort>,
    exec: Arc<dyn Executor>,
    runtime: Handle,
    state: Mutex<State>,
    immediate: Arc<Semaphore>,
    idle: Notify,
}
pub struct NvimBindingService {
    inner: Arc<Inner>,
    unsubscribe: Mutex<Option<Unsubscribe>>,
}
impl NvimBindingService {
    pub fn new(
        sessions: Arc<dyn SessionLookupPort>,
        exec: Arc<dyn Executor>,
        runtime: Handle,
    ) -> Self {
        #[cfg(test)]
        let exec = NEXT_EDITOR.take().unwrap_or(exec);
        Self {
            inner: Arc::new(Inner {
                sessions,
                exec,
                runtime,
                state: Mutex::default(),
                immediate: Arc::new(Semaphore::new(128)),
                idle: Notify::new(),
            }),
            unsubscribe: Mutex::default(),
        }
    }
    pub fn start(&self) {
        let mut subscription = self.unsubscribe.lock();
        if subscription.is_some() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let generation = self.inner.state.lock().generation;
        *subscription = Some(self.inner.sessions.on_session_update(Arc::new(move |id| {
            if let Some(inner) = weak.upgrade() {
                inner.schedule(id, generation)
            }
        })));
    }
    pub fn stop(&self) {
        let mut subscription = self.unsubscribe.lock();
        if let Some(unsubscribe) = subscription.take() {
            unsubscribe()
        }
        let mut state = self.inner.state.lock();
        state.generation = state.generation.wrapping_add(1);
        state.bindings.clear();
        state.scheduled.clear();
        state.queue.retain(|w| matches!(w, Work::Release(..)));
    }

    pub async fn bind(&self, params: &Value) -> Result<Value> {
        static SCHEMA: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
            json!({
            "type":"object","properties":{"sessionId":{"type":"string","format":"uuid"},
                "address":{"type":"string","x-normalize":"trim","minLength":1,"maxLength":4096},
                "live":{"type":"boolean"}},"required":["sessionId","address","live"]})
        });
        let params = crate::store::jobs::schema::parse_as(&SCHEMA, params, false)
            .map_err(|e| Error::new("INVALID_REQUEST", e.to_string()))?;
        let id = params["sessionId"].as_str().unwrap_or_default();
        let generation = self.inner.state.lock().generation;
        let record = self.inner.sessions.get(id)?;
        let binding =
            json!({"sessionId":record["id"],"address":params["address"],"worktree":record["cwd"]});
        if is_worker_live(&record) {
            {
                let mut state = self.inner.state.lock();
                if generation != state.generation {
                    return Ok(binding);
                }
                state.bindings.insert(id.into(), binding.clone());
            }
            // Concurrent updates may have occurred after lookup but before publication.
            self.inner.schedule(id, generation);
        } else if params["live"] == true {
            let permit = self
                .inner
                .immediate
                .clone()
                .acquire_owned()
                .await
                .expect("service owns the semaphore");
            let mut state = self.inner.state.lock();
            if state.generation == generation {
                state.queue.push_back(Work::Release(
                    binding.clone(),
                    worktree_subject(&record),
                    permit,
                ));
                self.inner.kick(&mut state);
            }
        }
        Ok(binding)
    }
    pub fn binding(&self, id: &str) -> Option<Value> {
        self.inner.state.lock().bindings.get(id).cloned()
    }
    pub async fn settle(&self, id: &str) {
        let generation = self.inner.state.lock().generation;
        self.inner.schedule(id, generation);
        self.settled().await;
    }
    pub async fn settled(&self) {
        loop {
            let idle = self.inner.idle.notified();
            if !self.inner.state.lock().draining {
                return;
            }
            idle.await;
        }
    }
}
impl Drop for NvimBindingService {
    fn drop(&mut self) {
        self.stop()
    }
}

impl Inner {
    fn schedule(self: &Arc<Self>, id: &str, generation: u64) {
        let mut state = self.state.lock();
        if generation != state.generation
            || !state.bindings.contains_key(id)
            || !state.scheduled.insert(id.into())
        {
            return;
        }
        state.queue.push_back(Work::Check(id.into()));
        self.kick(&mut state);
    }
    fn kick(self: &Arc<Self>, state: &mut State) {
        if !state.draining {
            state.draining = true;
            self.runtime.spawn(self.clone().drain());
        }
    }
    async fn drain(self: Arc<Self>) {
        loop {
            let (work, generation) = {
                let mut state = self.state.lock();
                let Some(work) = state.queue.pop_front() else {
                    state.draining = false;
                    self.idle.notify_waiters();
                    return;
                };
                if let Work::Check(id) = &work {
                    state.scheduled.remove(id);
                }
                (work, state.generation)
            };
            match work {
                Work::Check(id) => {
                    let record = self.sessions.get(&id);
                    if record.as_ref().is_ok_and(is_worker_live) {
                        continue;
                    }
                    let binding = {
                        let mut state = self.state.lock();
                        if generation != state.generation {
                            continue;
                        }
                        state.bindings.remove(&id)
                    };
                    if let (Some(binding), Ok(record)) = (binding, record) {
                        let _ = self.release(binding, worktree_subject(&record)).await;
                    }
                }
                Work::Release(binding, subject, _permit) => {
                    let _ = self.release(binding, subject).await;
                }
            }
        }
    }
    async fn release(&self, binding: Value, subject: String) -> Result<()> {
        let path = binding["worktree"].as_str().unwrap_or_default();
        let changes = worktree_changes(self.exec.as_ref(), path).await?;
        let request = worktree_request(
            binding["sessionId"].as_str().unwrap_or_default(),
            path,
            &subject,
            false,
            &changes,
        )?;
        let address = binding["address"].as_str().unwrap_or_default();
        call_nvim(
            self.exec.as_ref(),
            "nvim",
            address,
            EntryPoint::Refresh,
            &request,
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static NEXT_EDITOR: std::cell::Cell<Option<Arc<dyn Executor>>> = const { std::cell::Cell::new(None) };
}
