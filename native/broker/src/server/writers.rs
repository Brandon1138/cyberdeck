//! Blocking state writers that must finish before the broker lock is released.
//!
//! `BrokerServer::close()` aborts connection tasks after the drain limit, but a
//! `spawn_blocking` closure that already started keeps running. Each admitted
//! writer therefore carries an in-flight guard *inside* its closure, so the guard
//! lives exactly as long as the work, and the lifecycle waits for the count to
//! reach zero before it drops the lock. A replacement broker can then never
//! share the state directory with an old append or replace.
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static IDLE: Notify = Notify::const_new();

struct Guard;

impl Guard {
    fn enter() -> Self {
        IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        Guard
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if IN_FLIGHT.fetch_sub(1, Ordering::AcqRel) == 1 {
            IDLE.notify_waiters();
        }
    }
}

/// Acquire before spawn so the asynchronous gaps between blocking writes
/// cannot be mistaken for an idle broker during shutdown.
pub(crate) fn track<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let guard = Guard::enter();
    async move {
        let _guard = guard;
        work.await
    }
}

/// `spawn_blocking` for work that may write broker state.
pub fn spawn<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let guard = Guard::enter();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        work()
    })
}

/// Number of tracked writers still running.
pub fn in_flight() -> usize {
    IN_FLIGHT.load(Ordering::Acquire)
}

/// Resolves once no tracked writer is running.
pub async fn drained() {
    loop {
        let idle = IDLE.notified();
        tokio::pin!(idle);
        idle.as_mut().enable();
        if in_flight() == 0 {
            return;
        }
        idle.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guard_outlives_an_aborted_awaiter() {
        let (release, wait) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel::<()>();
        let handle = spawn(move || {
            started.send(()).unwrap();
            wait.recv().unwrap();
        });
        running.recv().unwrap();
        // Aborting the awaiting side does not stop the closure.
        handle.abort();
        let pending = tokio::time::timeout(Duration::from_millis(50), drained()).await;
        assert!(pending.is_err(), "drained while the writer still runs");
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), drained())
            .await
            .expect("drained after the writer finished");
    }
}
