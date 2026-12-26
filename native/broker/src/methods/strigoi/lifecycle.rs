use super::*;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Lifecycle {
    running: AtomicBool,
    confirmed_revision: AtomicU64,
    epoch: AtomicU64,
    busy: AtomicBool,
    dirty: AtomicBool,
    timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    subscription: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    retry: Mutex<Retry>,
    watch: Mutex<Watch>,
}
#[derive(Default)]
struct Watch {
    revision: Option<u64>,
    residents: HashSet<String>,
    targets: HashSet<String>,
}
#[derive(Default)]
struct Retry {
    revision: Option<u64>,
    delay: u64,
    storage: Option<String>,
    blocked_until: i64,
}
impl Lifecycle {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
    // Only a scheduling hint. A stale idempotent CAS response may never
    // displace watches for a more recent incarnation.
    pub(super) fn observe(&self, state: &Value) {
        let mut watch = self.watch.lock();
        let rev = num(&state["revision"]);
        if watch.revision.is_some_and(|r| r >= rev) {
            return;
        }
        watch.revision = Some(rev);
        watch.residents.clear();
        let mut add = |who: &Value| {
            if let Some(id) = who["sessionId"].as_str() {
                watch.residents.insert(id.to_owned());
            }
        };
        add(&state["activeBinding"]);
        let t = &state["transition"];
        if !terminal(t) {
            add(&t["predecessor"]);
            add(&t["successor"]);
        }
    }
    pub(super) fn watch_targets(&self, targets: HashSet<String>) {
        self.watch.lock().targets = targets;
    }
    fn relevant(&self, id: &str) -> bool {
        let watch = self.watch.lock();
        watch.revision.is_none() || watch.residents.contains(id) || watch.targets.contains(id)
    }
    fn clear(&self) {
        if let Some(task) = self.timer.lock().take() {
            task.abort()
        }
    }
    pub(super) fn fence(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.clear();
        *self.retry.lock() = Retry::default();
    }
    pub(super) fn inspect(&self, s: &mut Value) {
        if s["desired"] == "enabled"
            && let Some(detail) = &self.retry.lock().storage
        {
            s["hold"] = json!({"code":"succession-io-error","detail":detail,"sourceIds":[]});
        }
    }
}
pub(super) fn num(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default()
}
pub(super) fn terminal(t: &Value) -> bool {
    t.is_null() || matches!(text(&t["phase"]), "complete" | "aborted")
}
pub(super) fn resume_required(s: &Value) -> bool {
    matches!(
        text(&s["hold"]["code"]),
        "recovery-retries-exhausted"
            | "launch-retries-exhausted"
            | "launch-configuration-failed"
            | "continuity-evidence-unavailable"
    )
}
pub(super) fn at(v: &Value) -> i64 {
    jsjson::date_parse_ms(text(v)).unwrap_or_default()
}
pub(super) type Step = Result<Next>;
pub(super) enum Next {
    Again,
    Idle,
    Wait,
    By(i64),
}

impl Control {
    pub(super) fn permits(&self, epoch: u64) -> bool {
        self.lifecycle.running.load(Ordering::Acquire)
            && !self.runtime.maintenance_held()
            && self.lifecycle.epoch.load(Ordering::Acquire) == epoch
    }
    pub(super) fn now(&self) -> i64 {
        jsjson::date_parse_ms(&self.env.now()).unwrap_or_default()
    }
    pub(super) fn registry(&self) -> Result<&dyn SessionStarter> {
        self.runtime
            .sessions()
            .ok_or_else(|| code("STRIGOI_REGISTRY_UNAVAILABLE"))
    }
    pub(crate) fn quiesce(&self) {
        if let Ok(state) = self.read() {
            if state.get("activeBinding").is_some() {
                self.admission.freeze(&identity(&state));
            }
            if let Some(next) = state["transition"].get("successor") {
                self.admission.freeze(next);
            }
        }
    }
    pub(crate) fn start(self: &Arc<Self>) {
        if self.lifecycle.running.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.runtime.maintenance_held()
            && let Ok(s) = self.read()
            && s["desired"] != "enabled"
        {
            // Recover an interrupted operator stop before doing anything else.
            let _ = self.runtime.stop_detached(&s);
        }
        self.deadlines.connect(self);
        if let Some(reg) = self.runtime.sessions() {
            let weak = Arc::downgrade(self);
            let runtime = tokio::runtime::Handle::try_current().ok();
            let stop = reg.subscribe(Arc::new(move |id| {
                if let Some(control) = weak.upgrade()
                    && control.lifecycle.relevant(id)
                {
                    // Registry callbacks can arrive on a native observer thread.
                    let _entered = runtime.as_ref().map(tokio::runtime::Handle::enter);
                    control.wake()
                }
            }));
            *self.lifecycle.subscription.lock() = Some(stop);
        }
        self.wake();
    }
    pub(crate) fn dispose(&self) {
        self.lifecycle.running.store(false, Ordering::Release);
        self.lifecycle.fence();
        let stop = self.lifecycle.subscription.lock().take();
        if let Some(stop) = stop {
            stop()
        }
        self.quiesce();
    }
    fn schedule(self: &Arc<Self>, epoch: u64, delay: u64) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut timer = self.lifecycle.timer.lock();
        if !self.permits(epoch) {
            return;
        }
        if let Some(old) = timer.take() {
            old.abort()
        }
        let weak = Arc::downgrade(self);
        *timer = Some(handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay.max(1))).await;
            if let Some(control) = weak.upgrade()
                && control.permits(epoch)
            {
                control.wake()
            }
        }));
    }
    pub(super) fn wake(self: &Arc<Self>) {
        if !self.lifecycle.running.load(Ordering::Acquire) {
            return;
        }
        self.lifecycle.dirty.store(true, Ordering::Release);
        if self.lifecycle.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let control = self.clone();
        let work = move || {
            control.lifecycle.dirty.store(false, Ordering::Release);
            let epoch = control.lifecycle.epoch.load(Ordering::Acquire);
            if control.permits(epoch) {
                control.tick(epoch)
            }
            control.lifecycle.busy.store(false, Ordering::Release);
            if control.lifecycle.dirty.swap(false, Ordering::AcqRel) {
                control.wake()
            }
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            crate::server::writers::spawn(work);
        } else {
            work()
        }
    }
    fn tick(self: &Arc<Self>, epoch: u64) {
        let blocked = self.lifecycle.retry.lock().blocked_until - self.now();
        if blocked > 0 {
            self.schedule(epoch, blocked as u64);
            return;
        }
        self.lifecycle.clear();
        let outcome = self.drive(epoch);
        if !self.permits(epoch) {
            return;
        }
        let now = self.now();
        let mut retry = self.lifecycle.retry.lock();
        let mut deadline = i64::MAX;
        let mut due = 0;
        match outcome {
            Ok(next) => {
                retry.storage = None;
                if matches!(next, Next::Idle) {
                    *retry = Retry::default();
                    return;
                }
                if let Next::By(at) = next {
                    deadline = at
                }
                if let Ok(s) = self.read() {
                    if s["desired"] != "enabled" || resume_required(&s) {
                        return;
                    }
                    let rev = num(&s["revision"]);
                    if retry.revision != Some(rev) {
                        retry.revision = Some(rev);
                        retry.delay = 0
                    }
                    due = at(&s["transition"]["nextAttemptAt"]);
                }
            }
            Err(e) => {
                tracing::warn!(code=%e.code,"Strigoi lifecycle held");
                if matches!(
                    e.code.as_str(),
                    "ENOSPC" | "EIO" | "EROFS" | "STRIGOI_IO_ERROR"
                ) {
                    retry.storage = Some(format!(
                        "Strigoi succession held by storage failure ({}). Check disk space and write access. Retrying automatically.",
                        e.code
                    ));
                }
            }
        }
        let delay = retry.delay.max(1000);
        retry.delay = (delay * 2).min(300_000);
        let jitter = uuid::Uuid::new_v4().as_u128() % 200;
        let interval = if due > now {
            due - now
        } else {
            ((delay * (800 + jitter as u64) / 1000) as i64).min(deadline - now)
        }
        .max(1);
        if retry.storage.is_some() {
            retry.blocked_until = now + interval
        }
        drop(retry);
        self.schedule(epoch, interval as u64)
    }
    fn drive(&self, epoch: u64) -> Step {
        for _ in 0..20 {
            let s = self.read()?;
            if !self.permits(epoch) {
                return Ok(Next::Idle);
            }
            let t = &s["transition"];
            if s["hold"]["code"] == "continuity-evidence-unavailable" {
                self.quiesce();
                return Ok(Next::Idle);
            }
            if self.runtime.sessions().is_none() {
                // Retained-only startup can prove neither live execution nor failure.
                if s["desired"] == "enabled"
                    && s.get("hold").is_none()
                    && s.get("activeBinding").is_none()
                    && t["phase"] == "launching"
                    && t.get("successor").is_some()
                    && t.get("predecessor").is_none()
                {
                    self.passive_hold(&s,epoch,"launch-ownership-unresolved","Launch outcome has no matching owned execution or proven failure; do not start another process.")?;
                }
                return Ok(Next::Idle);
            }
            if t.get("predecessor").is_some()
                && s["desired"] == "enabled"
                && self.lifecycle.confirmed_revision.load(Ordering::Acquire) != num(&s["revision"])
            {
                if let Some(marker) = t["lastMutationId"].as_str() {
                    self.store.confirm_mutation(marker).map_err(store_error)?;
                }
                self.event(&s);
                self.lifecycle
                    .confirmed_revision
                    .store(num(&s["revision"]), Ordering::Release);
            }
            let step = if t.get("predecessor").is_some() && !terminal(t) {
                if s["desired"] != "enabled" {
                    return Ok(Next::Idle);
                }
                self.succession(&s, epoch)?
            } else if s.get("activeBinding").is_none() && t.get("successor").is_some() {
                self.resolve_launch(&s, epoch, false)?
            } else if s["desired"] != "enabled" || resume_required(&s) {
                return Ok(Next::Idle);
            } else if s.get("activeBinding").is_some() {
                let who = identity(&s);
                let id = text(&who["sessionId"]);
                if !self.runtime.owns(id)
                    || self.record(id)?.is_none_or(|r| !r["exitCode"].is_null())
                {
                    self.renew(
                        &s["incarnation"],
                        "runtime-recovery",
                        &format!("recovery:{}", num(&s["incarnation"])),
                        None,
                    )?;
                    Next::Again
                } else {
                    self.active(&s, epoch)?
                }
            } else {
                self.passive(&s, epoch)?
            };
            if !matches!(step, Next::Again) {
                return Ok(step);
            }
        }
        Ok(Next::Wait)
    }
    fn active(&self, s: &Value, epoch: u64) -> Step {
        let who = identity(s);
        let id = text(&who["sessionId"]);
        let reg = self.registry()?;
        let r = reg.get(id)?.ok_or_else(|| code("SESSION_NOT_FOUND"))?;
        let hold = if r["generation"] != who["generation"] {
            Some((
                "launch-ownership-unresolved",
                "Runtime generation differs from the active binding.",
            ))
        } else if r["executionState"] != "active" || !r["exitCode"].is_null() {
            Some((
                "provider-unavailable",
                "The owned runtime is not active; inspect provider evidence before recovery.",
            ))
        } else if reg.modal_open(&who)? {
            Some((
                "provider-permission-modal",
                "Provider requires operator input; no automatic answer or model turn.",
            ))
        } else {
            None
        };
        if let Some((kind, detail)) = hold {
            self.admission.freeze(&who);
            return self.passive_hold(s, epoch, kind, detail);
        }
        if s["hold"]["code"] == "provider-permission-modal" {
            return self.update(s, epoch, |next| remove(next, "hold"));
        }
        if s.get("hold").is_some() {
            return Ok(Next::Idle);
        }
        if s["transition"].get("predecessor").is_some() {
            reg.observe(&s["activeBinding"], &r)?;
        }
        let opened = self.store.with_authority(|| {
            let fresh = self.read()?;
            if fresh["revision"] == s["revision"]
                && self.permits(epoch)
                && self.runtime.owns(id)
                && reg.get(id)?.is_some_and(|r| {
                    r["generation"] == who["generation"]
                        && r["executionState"] == "active"
                        && r["exitCode"].is_null()
                })
                && !reg.modal_open(&who)?
            {
                self.admission.reopen(&who);
                return Ok(true);
            }
            Ok::<_, RpcError>(false)
        })?;
        if !opened {
            return Ok(Next::Wait);
        }
        let next = self.continue_foreground(s, epoch)?;
        self.flush_resident()?;
        Ok(next)
    }
    pub(super) fn passive_hold(&self, s: &Value, epoch: u64, kind: &str, detail: &str) -> Step {
        if s["hold"]["code"] != kind {
            self.update(s, epoch, |next| {
                next["hold"] = json!({"code":kind,"detail":detail,"sourceIds":[]})
            })?;
        }
        Ok(Next::Idle)
    }
}
