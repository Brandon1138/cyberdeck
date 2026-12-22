//! One subscription per writable session owner. Bus callbacks capture only
//! material edges. Disk and instruction effects are drained on writer threads.
use super::*;
use crate::{
    methods::{notify::Feed, sessions::core::SessionCore},
    runtime::contract::{RegistryError, SessionLookupPort, SessionUpdate, Subscription},
    server::writers,
};
use std::sync::{
    Weak,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Edge {
    generation: u64,
    terminal: bool,
    orc: bool,
}
#[derive(Default)]
struct Queue {
    pending: std::collections::VecDeque<(String, Edge)>,
    last: HashMap<String, Edge>,
    catch_up: bool,
}
struct Deadline {
    hard: i64,
    next: i64,
}
pub(crate) struct Watch {
    core: Weak<SessionCore>,
    shared: Weak<Shared>,
    subscription: Mutex<Option<Subscription>>,
    queue: Mutex<Queue>,
    deadlines: Mutex<HashMap<String, Deadline>>,
    readers: Mutex<HashMap<String, store::NativeTranscriptReader>>,
    wake: Arc<Notify>,
    closed: AtomicBool,
    serial: Mutex<()>,
}
fn clock() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}
impl Watch {
    pub(super) fn unschedule(&self, id: &str) {
        self.readers.lock().remove(id);
        if let Some(d) = self.deadlines.lock().get_mut(id) {
            d.next = i64::MAX;
        }
    }
    pub(super) fn track(&self, s: &Value) {
        let b = &s["budget"];
        let id = text(&s["subjectId"]);
        let allocation = &b["declaration"]["allocation"];
        let wall = allocation["unit"] == "wall-clock-ms";
        let start = millis(text(&s["origin"]["createdAt"]));
        let at = |ratio: f64| {
            start.saturating_add(
                (allocation["amount"].as_f64().unwrap_or_default() * ratio).ceil() as i64,
            )
        };
        let state = text(&b["enforcement"]["state"]);
        let hard = if state.starts_with("hard-") {
            0
        } else if wall {
            at(1.0)
        } else {
            i64::MAX
        };
        let next = match state {
            "soft-pending" | "hard-reached" => 0,
            "hard-stop-requested" => i64::MAX,
            _ if !wall => clock().saturating_add(1000),
            "active" => at(b["declaration"]["policy"]["softLimitRatio"]
                .as_f64()
                .unwrap_or(0.8)),
            _ => hard,
        };
        self.deadlines
            .lock()
            .insert(id.into(), Deadline { hard, next });
        self.wake.notify_one();
    }
    fn gate(&self, id: &str) -> Result<(), RegistryError> {
        if self
            .deadlines
            .lock()
            .get(id)
            .is_some_and(|d| d.hard <= clock())
        {
            return Err(RegistryError::new(
                "WORKER_BUDGET_EXHAUSTED",
                format!("Worker {id} hard budget reached; further work refused"),
            ));
        }
        Ok(())
    }
    fn changed(&self, id: &str) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        let Ok(session) = core.registry().session(id) else {
            return;
        };
        let edge = {
            let s = session.lock();
            Edge {
                generation: num(&s.record["generation"]),
                terminal: !s.record["exitCode"].is_null(),
                orc: s.record["kind"] == "orchestrator",
            }
        };
        let mut q = self.queue.lock();
        if q.last.get(id) == Some(&edge) {
            return;
        }
        if q.last.len() >= 4096 {
            q.last.clear()
        }
        q.last.insert(id.into(), edge);
        if q.pending.len() >= 4096 {
            q.catch_up = true;
        } else {
            q.pending.push_back((id.into(), edge));
        }
        self.wake.notify_one()
    }

    fn observe(
        &self,
        core: &SessionCore,
        shared: &Arc<Shared>,
        id: &str,
        edge: Option<Edge>,
    ) -> MethodResult {
        let Ok(mut r) = core.get(id) else {
            return Ok(Value::Null);
        };
        if r["kind"] == "orchestrator" {
            if let Some(edge) = edge {
                r["generation"] = edge.generation.into();
                r["exitCode"] = if edge.terminal { json!(1) } else { Value::Null };
            }
            let owned = core.registry().owns_process(id).unwrap_or(false);
            return Service::new(shared.clone()).run(vec![Arc::new(r)], |cx| {
                if let Some(b) = cx.binding(id)? {
                    cx.observe_owner(&b, owned)?
                }
                Ok(Value::Null)
            });
        }
        if self.closed.load(Ordering::Acquire) {
            return Ok(Value::Null);
        }
        // A resumed process has a fresh provider counter and can be bound
        // to a different transcript. Never reuse a previous generation's offsets.
        if edge.is_some() || !r["exitCode"].is_null() {
            self.readers.lock().remove(id);
        }
        Service::new(shared.clone()).run(vec![Arc::new(r)], |cx| {
            cx.reconcile(id, false)?;
            if let Some(s) = cx.state().subjects.get(id)
                && s.get("budget").is_some()
            {
                self.track(s);
                if cx.session(id).is_some_and(|r| !r["exitCode"].is_null())
                    && let Some(d) = self.deadlines.lock().get_mut(id)
                {
                    d.next = i64::MAX;
                }
            }
            Ok(Value::Null)
        })
    }

    fn drain(&self) -> Result<i64, RpcError> {
        let _one = self.serial.lock();
        let (Some(core), Some(shared)) = (self.core.upgrade(), self.shared.upgrade()) else {
            return Ok(i64::MAX);
        };
        let (pending, catch_up) = {
            let mut queue = self.queue.lock();
            (
                std::mem::take(&mut queue.pending),
                std::mem::take(&mut queue.catch_up),
            )
        };
        for (id, edge) in pending {
            self.observe(&core, &shared, &id, Some(edge))?;
        }
        if catch_up {
            for r in core.registry().list() {
                self.observe(&core, &shared, text(&r["id"]), None)?;
            }
        }
        if self.closed.load(Ordering::Acquire) {
            return Ok(i64::MAX);
        }
        let now = clock();
        let due = self
            .deadlines
            .lock()
            .iter_mut()
            .filter_map(|(id, d)| {
                if d.next > now {
                    return None;
                }
                d.next = now + 1000;
                Some(id.clone())
            })
            .collect::<Vec<_>>();
        for id in due {
            if self.closed.load(Ordering::Acquire) {
                break;
            }
            if core
                .worker_truth(&id)
                .is_ok_and(|truth| truth["terminal"] == true)
            {
                self.unschedule(&id);
                continue;
            }
            let mut reader = self.readers.lock().remove(&id);
            if let Err(e) = budget::check(&shared, &core, &id, &mut reader) {
                tracing::warn!(code=%e.code,"Budget check failed");
                if let Some(d) = self.deadlines.lock().get_mut(&id) {
                    let now = clock();
                    let retry = now + 1000;
                    d.next = if d.hard > now {
                        retry.min(d.hard)
                    } else {
                        retry
                    };
                }
            }
            if let Some(reader) = reader {
                self.readers.lock().insert(id, reader);
            }
        }
        Ok(self
            .deadlines
            .lock()
            .values()
            .map(|d| d.next)
            .min()
            .unwrap_or(i64::MAX))
    }
}
/// A live resident observation has registry ownership evidence. The startup
/// pass over persisted bindings deliberately has none. Keep the two separate.
pub(crate) fn resident_session(
    shared: Arc<Shared>,
    core: &SessionCore,
    binding: &Value,
    session: &Value,
) -> MethodResult {
    let id = text(&binding["sessionId"]);
    let owned = core.registry().owns_process(id).unwrap_or(false);
    let current = core.get(id).map_err(|e| RpcError::new(e.code, e.message))?;
    if current["generation"] != session["generation"] || current["id"] != id {
        return Ok(Value::Null);
    }
    Service::new(shared).run(vec![Arc::new(current)], |cx| {
        let state = cx
            .shared
            .bindings
            .lock()
            .resident_state()
            .map_err(store_error)?;
        cx.observe_resident(&state, binding, owned)?;
        Ok(Value::Null)
    })
}

impl Context<'_> {
    pub(super) fn observe_resident(
        &mut self,
        state: &Value,
        binding: &Value,
        owned: bool,
    ) -> Result<(), RpcError> {
        let id = text(&binding["sessionId"]);
        if binding["kind"] == "resident"
            && state["activeBinding"] == *binding
            && self
                .session(id)
                .is_some_and(|r| r["generation"] == state["activeGeneration"])
        {
            self.observe_owner(binding, owned)?;
        }
        Ok(())
    }
    pub(super) fn observe_owner(&mut self, b: &Value, owned: bool) -> Result<(), RpcError> {
        let c = controller(b);
        let cid = text(&c["controllerId"]);
        let id = text(&b["sessionId"]);
        let resident = b["kind"] == "resident";
        // Do not move an earlier generation's disconnect deadline forward.
        // On expiry the ordinary liveness fold banks old orphaned leases
        // before any new credential can be issued to the successor.
        if resident
            && owned
            && self.session(id).is_some_and(|r| r["exitCode"].is_null())
            && let Some(previous) = self.state().liveness.get(cid)
            && previous["state"] == "disconnected"
        {
            let now = self.now();
            if self.state().subjects.values().any(|s| {
                s["lease"]["controller"]["controllerId"] == cid
                    && controlled(s)
                    && !expired(s, previous, &now)
                    && self.credential(cid, text(&s["subjectId"])).is_none_or(|t| {
                        t.version != num(&s["lease"]["version"])
                            || digest(&t.token) != s["lease"]["tokenHash"]
                    })
            }) {
                return Ok(());
            }
        }
        self.observe_session(&c, id, false, resident && !owned)
    }
}
pub(crate) fn start(
    shared: Arc<Shared>,
    core: Arc<SessionCore>,
    feed: &Feed,
) -> Result<(), RpcError> {
    let w = Arc::new(Watch {
        core: Arc::downgrade(&core),
        shared: Arc::downgrade(&shared),
        subscription: Default::default(),
        queue: Default::default(),
        deadlines: Default::default(),
        readers: Default::default(),
        wake: Default::default(),
        closed: Default::default(),
        serial: Default::default(),
    });
    let gate = w.clone();
    if !core.install_budget_gate(Arc::new(move |id| gate.gate(id))) {
        return Err(internal("Budget gate already installed"));
    }
    feed.custody.lock().watch = Arc::downgrade(&w);
    Service::new(shared).run(vec![], |cx| {
        for s in cx
            .state()
            .subjects
            .values()
            .filter(|s| s.get("budget").is_some())
        {
            let Ok(r) = core.get(text(&s["subjectId"])) else {
                continue;
            };
            w.track(s);
            if !r["exitCode"].is_null()
                && let Some(d) = w.deadlines.lock().get_mut(text(&s["subjectId"]))
            {
                d.next = i64::MAX;
            }
        }
        Ok(Value::Null)
    })?;
    let owner = Arc::downgrade(&w);
    *w.subscription.lock() = Some(core.registry().bus.subscribe(move |e| {
        if let SessionUpdate::Session(id) = e
            && let Some(w) = owner.upgrade()
        {
            w.changed(id)
        }
    }));
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let weak = Arc::downgrade(&w);
        let wake = w.wake.clone();
        let mut at = w.drain()?;
        handle.spawn(async move{
            loop{
                tokio::select!{
                    _=wake.notified()=>{},
                    _=tokio::time::sleep(Duration::from_millis(if at == i64::MAX { 60000 } else { at.saturating_sub(clock()).clamp(0,1000) as u64 }))=>{}
                }
                let Some(w)=weak.upgrade()else{break};
                if w.subscription.lock().is_none(){break}
                at=match writers::spawn(move||w.drain()).await{
                    Ok(Ok(at))=>at,
                    _=>{
                        if let Some(w)=weak.upgrade(){w.queue.lock().catch_up=true}
                        tracing::warn!("Failed to observe worker state, retrying");
                        clock()+1000
                    }
                };
            }
        });
    }
    Ok(())
}
pub(crate) fn close(feed: &Feed) {
    let w = feed.custody.lock().watch.upgrade();
    if let Some(w) = w {
        w.closed.store(true, Ordering::Release);
        drop(w.serial.lock());
        w.readers.lock().clear();
    }
}
pub(crate) fn flush(feed: &Feed) -> std::io::Result<()> {
    let w = feed.custody.lock().watch.upgrade();
    if let Some(w) = w {
        w.subscription.lock().take();
        w.wake.notify_one();
        w.drain().map_err(std::io::Error::other)?;
    }
    Ok(())
}
