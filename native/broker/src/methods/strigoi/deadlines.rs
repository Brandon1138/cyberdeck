//! A lost result cannot authorize a second submit or concurrent recovery.
//! The caller is already a blocking writer. Outstanding work stays tracked
//! by server::writers even when the lifecycle publishes the timeout hold.
use super::*;
use parking_lot::Mutex;
use std::sync::{
    OnceLock, Weak,
    mpsc::{self, Receiver, RecvTimeoutError},
};
use std::time::Duration;

struct Pending {
    id: String,
    result: Receiver<Result<Vec<Value>>>,
    failure: Option<RpcError>,
}
#[derive(Default)]
pub(super) struct Deadlines {
    owner: OnceLock<Weak<Control>>,
    recovery: Mutex<Option<Pending>>,
}
impl Deadlines {
    pub(super) fn connect(&self, control: &Arc<Control>) {
        let _ = self.owner.set(Arc::downgrade(control));
    }
    pub(super) fn start<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Control) -> Result<T> + Send + 'static,
    ) -> Result<Receiver<Result<T>>> {
        let owner = self
            .owner
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| code("STRIGOI_REGISTRY_UNAVAILABLE"))?;
        let (send, result) = mpsc::sync_channel(1);
        let run = move || {
            let _ = send.send(work(&owner));
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            crate::server::writers::spawn(run);
        } else {
            // Synchronous fixture registries have no asynchronous process work.
            run()
        }
        Ok(result)
    }
    pub(super) fn wait<T>(&self, rx: &Receiver<Result<T>>) -> Result<Option<T>> {
        match rx.recv_timeout(Duration::from_secs(120)) {
            Ok(value) => value.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                Err(internal("Missing resident operation result"))
            }
        }
    }
}
impl Control {
    pub(super) fn wait_for_recovery(&self, s: &Value, epoch: u64) -> Result<Option<Vec<Value>>> {
        let id = text(&s["transition"]["id"]);
        // Only one lifecycle tick is admitted at a time. Never hold the slot
        // mutex while waiting or calling a registry / worker participant.
        let prior = self.deadlines.recovery.lock().take();
        let mut work = match prior.filter(|p| p.id == id) {
            Some(p) => p,
            None => {
                let snapshot = s.clone();
                Pending {
                    id: id.into(),
                    failure: None,
                    result: self
                        .deadlines
                        .start(move |control| control.participants(&snapshot, epoch))?,
                }
            }
        };
        // An ambiguous failed participant retains its result for this transition,
        // just like the same rejected reconciliation promise in the TS driver.
        let result = if let Some(err) = &work.failure {
            Err(RpcError::new(&err.code, &err.message))
        } else {
            self.deadlines.wait(&work.result)
        };
        if let Err(err) = &result {
            work.failure = Some(RpcError::new(&err.code, &err.message));
        }
        if !matches!(result, Ok(Some(_))) {
            *self.deadlines.recovery.lock() = Some(work)
        }
        result
    }
}
