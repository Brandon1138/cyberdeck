//! Attach exit is not guest exit. Serialize finalization, but let a force
//! request reach the guest even during an outstanding graceful stop.
use super::*;
use bytes::Bytes;
use nix::sys::signal::Signal;
use std::sync::Weak;
#[derive(Default)]
struct State {
    outcome: Option<ProcessExit>,
    pending: bool,
    escalating: bool,
    force: bool,
    retry: bool,
    sinks: IndexMap<Uuid, Sink>,
}
pub(super) struct Guest {
    owner: OrbStackExecutor,
    r: Value,
    handle: RuntimeHandle,
    this: Weak<Self>,
    state: Mutex<State>,
    exit: Mutex<Option<Subscription>>,
    resize: tokio::sync::watch::Sender<Option<(u16, u16)>>,
}
impl Guest {
    pub fn attach(owner: OrbStackExecutor, r: Value, handle: RuntimeHandle) -> RuntimeHandle {
        let (resize, mut receiver) = tokio::sync::watch::channel(None);
        let guest = Arc::new_cyclic(|this| Self {
            owner,
            r,
            handle,
            this: this.clone(),
            state: Default::default(),
            exit: Default::default(),
            resize,
        });
        let weak = guest.this.clone();
        let (_, exit) = guest.handle.subscribe(Arc::new(move |event| {
            if matches!(event, RuntimeEvent::Exit(_))
                && let Some(g) = weak.upgrade()
            {
                g.finish(false)
            }
        }));
        *guest.exit.lock() = Some(exit);
        let weak = guest.this.clone();
        tokio::spawn(async move {
            while receiver.changed().await.is_ok() {
                let Some(g) = weak.upgrade() else { break };
                let Some((cols, rows)) = *receiver.borrow_and_update() else {
                    continue;
                };
                if g.owner.client.resize(&g.r, cols, rows).await.is_err() {
                    g.owner.health.failure()
                }
            }
        });
        guest
    }
    fn finish(&self, force: bool) {
        let Some(g) = self.this.upgrade() else { return };
        let escalate = {
            let mut s = self.state.lock();
            s.force |= force;
            if s.outcome.is_some() {
                return;
            }
            if s.pending {
                if !force || s.escalating {
                    return;
                }
                s.escalating = true;
                true
            } else {
                s.pending = true;
                false
            }
        };
        tokio::spawn(async move {
            let stopped = g.owner.client.stop(&g.r, force).await;
            let code = stopped
                .ok()
                .flatten()
                .filter(|v| v["State"]["Running"] == false)
                .and_then(|v| v["State"]["ExitCode"].as_i64())
                .and_then(|n| i32::try_from(n).ok());
            let mut retry = false;
            let outcome = {
                let mut s = g.state.lock();
                if escalate {
                    s.escalating = false
                } else {
                    s.pending = false
                }
                if s.outcome.is_some() {
                    return;
                }
                if let Some(exit_code) = code {
                    let exit = ProcessExit {
                        exit_code,
                        signal: None,
                    };
                    s.outcome = Some(exit);
                    Some((exit, s.sinks.values().cloned().collect::<Vec<_>>()))
                } else {
                    g.owner.health.failure();
                    if !s.retry {
                        s.retry = true;
                        retry = true
                    }
                    None
                }
            };
            if let Some((exit, sinks)) = outcome {
                let _ = g.handle.kill(None);
                g.owner.release(&g.r);
                for sink in sinks {
                    sink(RuntimeEvent::Exit(exit))
                }
            } else if retry {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let force = {
                    let mut s = g.state.lock();
                    s.retry = false;
                    s.force
                };
                g.finish(force);
            }
        });
    }
}
impl ProviderSessionTerminal for Guest {
    fn snapshot(&self) -> Bytes {
        self.handle.snapshot()
    }
    fn write(&self, data: Bytes) -> Result<()> {
        self.handle.write(data)
    }
}
impl SessionRuntime for Guest {
    fn pid(&self) -> u32 {
        self.handle.pid()
    }
    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        if cols != 0 && rows != 0 {
            self.handle.resize(cols, rows)?;
            self.resize.send_replace(Some((cols, rows)));
        }
        Ok(())
    }
    fn kill(&self, signal: Option<Signal>) -> Result<()> {
        self.finish(signal == Some(Signal::SIGKILL));
        Ok(())
    }
    fn subscribe(&self, sink: Sink) -> (Bytes, Subscription) {
        let id = Uuid::new_v4();
        let mut state = self.state.lock();
        state.sinks.insert(id, sink.clone());
        let weak = self.this.clone();
        let (replay, sub) = self.handle.subscribe(Arc::new(move |event| {
            if !matches!(event, RuntimeEvent::Exit(_))
                && weak
                    .upgrade()
                    .is_some_and(|g| g.state.lock().outcome.is_none())
            {
                sink(event)
            }
        }));
        if let Some(exit) = state.outcome {
            let weak = self.this.clone();
            tokio::spawn(async move {
                tokio::task::yield_now().await;
                if let Some(s) = weak
                    .upgrade()
                    .and_then(|g| g.state.lock().sinks.get(&id).cloned())
                {
                    s(RuntimeEvent::Exit(exit))
                }
            });
        }
        let weak = self.this.clone();
        (
            replay,
            Subscription::new(move || {
                drop(sub);
                if let Some(g) = weak.upgrade() {
                    g.state.lock().sinks.shift_remove(&id);
                }
            }),
        )
    }
}
