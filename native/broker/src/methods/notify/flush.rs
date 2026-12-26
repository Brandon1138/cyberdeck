//! Split a flush at native reconciliation. The synchronous pass owns the
//! binding gate only while selecting, fencing and committing. A second pass
//! reloads the durable head and route before consuming a one-shot render.
use super::{
    delivery::{Written, eligible},
    instructions::reached,
    *,
};
use crate::server::writers;
use std::ops::ControlFlow::{self, Break, Continue};
use tokio::{sync::watch, task::JoinHandle};

pub type Prepared = Box<dyn FnOnce(&Value, &str) -> Result<Render> + Send>;
pub type Preparation = futures::future::BoxFuture<'static, Prepared>;

#[derive(PartialEq)]
struct Route([String; 4]);
impl Route {
    fn new(row: &Value) -> Self {
        Self(
            ["id", "targetSessionId", "actorSessionId", "senderSessionId"]
                .map(|key| text(&row[key]).to_owned()),
        )
    }
}

pub(super) struct Ready {
    route: Route,
    pub render: Prepared,
}
impl Ready {
    pub fn matches(&self, row: &Value) -> bool {
        self.route == Route::new(row)
    }
}
pub(super) struct Request(Route, Preparation);
pub(super) enum Attempt<T = Value> {
    Done(T),
    Written(Written),
    Prepare(Request),
}
impl Attempt {
    pub fn prepare(row: &Value, task: Preparation) -> Self {
        Self::Prepare(Request(Route::new(row), task))
    }
}

// One outstanding reconciliation per recipient. Only the signal is shared,
// never a record, credential, or provider input. A second RPC queues behind
// the first, while automatic delivery boundaries coalesce into its recheck.
#[derive(Default)]
pub(super) struct Flights {
    active: HashMap<String, watch::Sender<()>>,
    // After a write, block only while this instruction is still eligible.
    // An acknowledgment can release the recipient before the catalog put.
    settling: HashMap<String, watch::Sender<()>>,
    closing: bool,
}
struct Owner {
    feed: Arc<Feed>,
    id: String,
    key: String,
    writing: Option<String>,
}
impl Owner {
    fn park(&mut self, instruction: &str) {
        let mut flights = self.feed.flushes.lock();
        let done = flights.active.remove(&self.key).expect("owned preparation");
        flights.settling.insert(instruction.into(), done);
        self.writing = Some(instruction.into());
    }

    fn resume(&mut self) -> bool {
        let mut flights = self.feed.flushes.lock();
        // A shared resident address can already have a different owner. Its
        // recheck owns the remaining queue and its completion signal.
        if flights.active.contains_key(&self.key) {
            return false;
        }
        let instruction = self.writing.take().expect("owned attempt");
        let done = flights
            .settling
            .remove(&instruction)
            .expect("owned attempt");
        flights.active.insert(self.key.clone(), done);
        true
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        let mut flights = self.feed.flushes.lock();
        if let Some(instruction) = &self.writing {
            flights.settling.remove(instruction);
        } else {
            flights.active.remove(&self.key);
        }
    }
}
enum Started {
    Done(Vec<Value>),
    Busy(watch::Receiver<()>),
    Running(JoinHandle<Result<Vec<Value>>>),
}

#[derive(Default)]
struct Pass {
    results: Vec<Value>,
    seen: HashSet<String>,
    blocker: Option<usize>,
}
impl Pass {
    fn advance(
        &mut self,
        feed: &Feed,
        records: Vec<Value>,
        mut ready: Option<Ready>,
    ) -> Result<Attempt<()>> {
        if records.iter().any(|r| {
            r.get("logicalRecipient").is_some()
                && r["status"] == "rendered"
                && !self.seen.contains(text(&r["id"]))
        }) {
            return Ok(Attempt::Done(()));
        }
        for mut r in records.into_iter().filter(eligible) {
            if self.seen.contains(text(&r["id"])) {
                continue;
            }
            if let Some(index) = self.blocker {
                let head = &self.results[index];
                let wake = r["submissionKind"] == "wake";
                let hold = if head["status"] == "rendered" {
                    "composer-occupied"
                } else {
                    head["holdReason"].as_str().unwrap_or("composer-occupied")
                };
                if !wake || hold != "human-controller" {
                    remove(&mut r, &["holdDetail"]);
                    extend(&mut r, head, &["holdDetail"]);
                    r["holdReason"] = if wake && !hold.starts_with("wake-") {
                        json!(format!("wake-{hold}"))
                    } else {
                        json!(hold)
                    };
                    self.seen.insert(text(&r["id"]).to_owned());
                    self.results.push(feed.persist(r, "queued")?);
                    continue;
                }
            }
            match feed.try_deliver(r, ready.take())? {
                Attempt::Prepare(request) => return Ok(Attempt::Prepare(request)),
                Attempt::Written(written) => return Ok(Attempt::Written(written)),
                Attempt::Done(row) => self.record(row),
            }
        }
        Ok(Attempt::Done(()))
    }

    fn record(&mut self, row: Value) {
        let bypass = row.get("workflowRunId").is_some()
            && row["holdReason"] == "STRIGOI_WORKFLOW_CONTINUATION_REQUIRED"
            && row.get("renderedAt").is_none()
            && row["submissionAttempt"]["outcome"] != "unknown";
        if self.blocker.is_none()
            && !bypass
            && !reached(text(&row["status"]))
            && !matches!(text(&row["status"]), "undelivered" | "cancelled")
        {
            self.blocker = Some(self.results.len());
        }
        self.seen.insert(text(&row["id"]).to_owned());
        self.results.push(row);
    }
}

async fn finish(mut owner: Owner, mut pass: Pass, mut request: Request) -> Result<Vec<Value>> {
    loop {
        let Request(route, prepare) = request;
        let ready = Ready {
            route,
            render: prepare.await,
        };
        let step = writers::spawn(move || {
            let feed = owner.feed.clone();
            feed.flush_prepared(owner, pass, ready)
        })
        .await
        .map_err(internal)??;
        match step {
            Break(rows) => return Ok(rows),
            Continue(state) => (owner, pass, request) = state,
        }
    }
}

type Progress = ControlFlow<Vec<Value>, (Owner, Pass, Request)>;

impl Feed {
    /// True while a completed terminal write still waits for its receipt.
    pub(super) fn settling(&self, instruction: &str) -> bool {
        self.flushes.lock().settling.contains_key(instruction)
    }

    // This tracked blocking writer is the outermost binding scope. Native
    // preparation has already finished and no admission outlives advance().
    fn flush_prepared(&self, mut owner: Owner, mut pass: Pass, ready: Ready) -> Result<Progress> {
        let gate = records::authority(self.root()).map_err(store_error)?;
        let mut authority = gate.lock();
        let mut ready = Some(ready);
        loop {
            let resident = self.resident_target(&owner.id)?;
            let records = self.candidates(&owner.id, resident)?;
            match pass.advance(self, records, ready.take())? {
                Attempt::Done(()) => break,
                Attempt::Prepare(next) => return Ok(Continue((owner, pass, next))),
                Attempt::Written(Written {
                    instruction,
                    target,
                    finish,
                }) => {
                    owner.park(&instruction);
                    // The durable fence remains in place. Never hold binding
                    // authority while waiting for the serialized catalog put.
                    let result = parking_lot::ReentrantMutexGuard::unlocked(&mut authority, finish);
                    match self.settle_written(&instruction, &target, result)? {
                        Break(row) => {
                            pass.results.push(row);
                            break;
                        }
                        Continue(row) => {
                            pass.record(row);
                            if !owner.resume() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        // Release before unlocking the queue so an arriving enqueue cannot
        // miss this final recheck.
        drop(owner);
        Ok(Break(pass.results))
    }

    fn begin_flush(&self, id: &str) -> Result<Started> {
        if self.defer(id) {
            return Ok(Started::Done(vec![]));
        }
        self.serialized(|| {
            let resident = self.resident_target(id)?;
            let key = if resident { "resident:strigoi" } else { id };
            {
                let flights = self.flushes.lock();
                if flights.closing {
                    return Ok(Started::Done(vec![]));
                }
                if let Some(active) = flights.active.get(key) {
                    return Ok(Started::Busy(active.subscribe()));
                }
            }
            let records = self.candidates(id, resident)?;
            {
                let flights = self.flushes.lock();
                if !flights.settling.is_empty()
                    && let Some(done) = records
                        .iter()
                        .filter(|r| eligible(r))
                        .find_map(|r| flights.settling.get(text(&r["id"])))
                {
                    return Ok(Started::Busy(done.subscribe()));
                }
            }
            let mut pass = Pass::default();
            let request = match pass.advance(self, records, None)? {
                Attempt::Done(()) => return Ok(Started::Done(pass.results)),
                Attempt::Prepare(request) => request,
                Attempt::Written(_) => unreachable!("only a prepared renderer can write"),
            };
            let feed = self
                .shared
                .coordination
                .feed
                .get()
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| internal("Live instruction queue is unavailable"))?;
            let mut flights = self.flushes.lock();
            if flights.closing {
                return Ok(Started::Done(pass.results));
            }
            flights.active.insert(key.into(), watch::channel(()).0);
            drop(flights);
            let owner = Owner {
                feed,
                id: id.into(),
                key: key.into(),
                writing: None,
            };
            Ok(Started::Running(tokio::spawn(finish(owner, pass, request))))
        })
    }

    pub fn flush_instructions(&self, id: &str) -> Result<Vec<Value>> {
        match self.begin_flush(id)? {
            Started::Done(rows) => Ok(rows),
            Started::Running(_) | Started::Busy(_) => Ok(vec![]),
        }
    }

    pub(crate) async fn flush_rpc(self: Arc<Self>, id: String) -> MethodResult {
        loop {
            let (feed, target) = (self.clone(), id.clone());
            match writers::spawn(move || feed.begin_flush(&target))
                .await
                .map_err(internal)??
            {
                Started::Done(rows) => return Ok(Value::Array(rows)),
                Started::Running(job) => return job.await.map_err(internal)?.map(Value::Array),
                Started::Busy(mut done) => {
                    let _ = done.changed().await;
                }
            }
        }
    }

    pub(crate) async fn drain_flushes(&self) {
        let pending = {
            let mut flights = self.flushes.lock();
            flights.closing = true;
            flights
                .active
                .values()
                .chain(flights.settling.values())
                .map(watch::Sender::subscribe)
                .collect::<Vec<_>>()
        };
        for mut done in pending {
            let _ = done.changed().await;
        }
    }
}
