//! Reserve under the jobs mutex, handshake without it, then recheck before
//! publishing. Only one handshake owns the pump, as in JobControlPlane.pump.
use super::*;
use crate::{server::writers, store::jobs::Dispatch};
use parking_lot::Condvar;
use std::{
    collections::{HashMap, VecDeque},
    sync::Weak,
    time::{Duration, Instant},
};

type Plane = Mutex<Option<(JobControlPlane, Value)>>;
type Unsubscribe = Box<dyn FnOnce() + Send>;
pub(crate) type Pump = tokio::task::JoinHandle<Result<Option<Value>, RpcError>>;

#[derive(Default)]
struct Pending {
    reserved: HashMap<String, bool>,
    starting: Option<String>,
    early: Option<Value>,
    queue: VecDeque<Value>,
    running: bool,
    closed: bool,
}
pub(crate) struct Reports {
    live: Weak<Plane>,
    state: Mutex<Pending>,
    drained: Condvar,
    idle: tokio::sync::Notify,
    pub(super) subscriptions: Mutex<Vec<Unsubscribe>>,
}
impl Reports {
    pub(crate) fn new(live: &Arc<Plane>) -> Arc<Self> {
        Arc::new(Self {
            live: Arc::downgrade(live),
            state: Mutex::default(),
            drained: Condvar::new(),
            idle: Default::default(),
            subscriptions: Mutex::default(),
        })
    }
    pub(super) fn listen(self: &Arc<Self>) -> Listener {
        let weak = Arc::downgrade(self);
        let runtime = Handle::current();
        Arc::new(move |report| {
            if let Some(reports) = weak.upgrade() {
                let _guard = runtime.enter();
                reports.publish(report)
            }
        })
    }

    fn reserve(&self, plane: &mut JobControlPlane) -> Result<Option<Dispatch>, RpcError> {
        while let Some(dispatch) = plane.reserve().map_err(rpc)? {
            let mut s = self.state.lock();
            if !s.closed && s.reserved.len() + s.queue.len() < 1024 {
                s.starting = Some(dispatch.id.clone());
                s.reserved
                    .insert(dispatch.id.clone(), dispatch.writes_state());
                return Ok(Some(dispatch));
            }
            drop(s);
            plane
                .finish_dispatch(&dispatch.id, Err("Job report queue at capacity".into()))
                .map_err(rpc)?;
        }
        Ok(None)
    }

    pub(crate) fn launch(
        self: &Arc<Self>,
        plane: &mut JobControlPlane,
        live: &Arc<Plane>,
        reply: Option<&str>,
    ) -> Result<Option<Pump>, RpcError> {
        let Some(dispatch) = self.reserve(plane)? else {
            return Ok(None);
        };
        let live = live.clone();
        let reply = reply.map(str::to_owned);
        let reports = self.clone();
        // Detaching a client must not cancel an admitted provider handshake.
        let pump = async move {
            let mut current = dispatch;
            let mut record = None;
            loop {
                let id = current.id.clone();
                let result = match writers::spawn(move || current.begin()).await {
                    Ok(handshake) => handshake.await,
                    Err(e) => Err(e.to_string()),
                };
                let owner = live.clone();
                let callbacks = reports.clone();
                let wanted = reply.as_ref() == Some(&id);
                let (next, updated) = writers::spawn(move || {
                    let mut guard = owner.lock();
                    let (plane, _) = guard.as_mut().expect("started");
                    let accepted = result.is_ok();
                    let published = plane.finish_dispatch(&id, result);
                    callbacks.release(&id, accepted);
                    published.map_err(rpc)?;
                    let updated = if wanted {
                        plane.snapshot(&id).map(|mut row| row["record"].take())
                    } else {
                        None
                    };
                    callbacks.reserve(plane).map(|next| (next, updated))
                })
                .await
                .map_err(internal)??;
                if updated.is_some() {
                    record = updated;
                }
                let Some(next) = next else { return Ok(record) };
                current = next;
            }
        };
        Ok(Some(tokio::spawn(writers::track(pump))))
    }

    fn release(self: &Arc<Self>, id: &str, accepted: bool) {
        let mut s = self.state.lock();
        s.starting = None;
        let early = s.early.take();
        if !accepted {
            s.reserved.remove(id);
            self.signal();
        } else if let Some(report) = early {
            self.enqueue(&mut s, id, report);
        }
    }

    fn publish(self: &Arc<Self>, report: &Value) {
        let Some(id) = report["jobId"].as_str() else {
            return;
        };
        let mut s = self.state.lock();
        if s.closed || !s.reserved.contains_key(id) {
            return;
        }
        if s.starting.as_deref() == Some(id) {
            s.early.get_or_insert_with(|| report.clone());
        } else {
            self.enqueue(&mut s, id, report.clone());
        }
    }

    fn enqueue(self: &Arc<Self>, s: &mut Pending, id: &str, report: Value) {
        s.reserved.remove(id);
        s.queue.push_back(report);
        if !std::mem::replace(&mut s.running, true) {
            let reports = self.clone();
            writers::spawn(move || reports.pump());
        }
    }

    fn pump(self: &Arc<Self>) {
        loop {
            let report = {
                let mut s = self.state.lock();
                let Some(report) = s.queue.pop_front() else {
                    s.running = false;
                    self.signal();
                    return;
                };
                report
            };
            if let Some(live) = self.live.upgrade()
                && let Some((plane, _)) = live.lock().as_mut()
            {
                if let Err(e) = plane.report(&report) {
                    tracing::error!(code=%e.code(),"job report persistence failed")
                } else if let Err(e) = self.launch(plane, &live, None) {
                    tracing::error!(code=%e.code,"job admission failed")
                }
            }
        }
    }

    fn signal(&self) {
        self.drained.notify_all();
        self.idle.notify_one();
    }

    pub(crate) fn shutdown(self: &Arc<Self>) {
        // The scheduler is closed. Preserve the normal five-second cancellation
        // window, but never abandon a state writer or starve its blocking pool.
        let mut s = self.state.lock();
        let deadline = Instant::now() + Duration::from_secs(5);
        while s.running || !s.reserved.is_empty() {
            if self.drained.wait_until(&mut s, deadline).timed_out() {
                tracing::warn!(
                    pending = s.reserved.len(),
                    "provider cancellation drain deadline"
                );
                // Only state-writing supervisors can publish past the deadline.
                // A late headless acceptance must not reopen callback intake.
                s.reserved.retain(|_, writes| *writes);
                if (s.running || !s.reserved.is_empty())
                    && let Some(live) = self.live.upgrade()
                {
                    let reports = self.clone();
                    tokio::spawn(writers::track(async move {
                        let _owner = live;
                        loop {
                            let idle = reports.idle.notified();
                            {
                                let mut s = reports.state.lock();
                                if !s.running && s.reserved.is_empty() {
                                    s.closed = true;
                                    break;
                                }
                            }
                            idle.await;
                        }
                        reports.unsubscribe();
                    }));
                    return;
                }
                break;
            }
        }
        s.closed = true;
        drop(s);
        self.unsubscribe();
    }

    fn unsubscribe(&self) {
        for unsubscribe in self.subscriptions.lock().drain(..) {
            unsubscribe()
        }
    }
}
impl Drop for Reports {
    fn drop(&mut self) {
        for unsubscribe in self.subscriptions.get_mut().drain(..) {
            unsubscribe()
        }
    }
}
