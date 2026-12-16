//! Split a flush at native reconciliation. The synchronous pass owns the
//! binding gate only while selecting, fencing and committing. A second pass
//! reloads the durable head and route before consuming a one-shot render.
use super::{delivery::eligible, instructions::reached, *};
use crate::server::writers;
use std::ops::ControlFlow::{Break, Continue};
use tokio::{sync::watch, task::JoinHandle};

pub type Prepared = Box<dyn FnOnce(&Value, &str) -> MethodResult + Send>;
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
pub(super) enum Attempt {
    Receipt(Value),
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
    closing: bool,
}
struct Owner {
    feed: Arc<Feed>,
    id: String,
    key: String,
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.feed.flushes.lock().active.remove(&self.key);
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
        id: &str,
        resident: bool,
        mut ready: Option<Ready>,
    ) -> Result<Option<Request>> {
        let records = feed.candidates(id, resident)?;
        if records
            .iter()
            .any(|r| r.get("logicalRecipient").is_some() && r["status"] == "rendered")
        {
            return Ok(None);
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
            let row = match feed.try_deliver(r, ready.take())? {
                Attempt::Prepare(request) => return Ok(Some(request)),
                Attempt::Receipt(row) => row,
            };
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
        Ok(None)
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
            feed.serialized(move || {
                let resident = owner.feed.resident_target(&owner.id)?;
                let next = pass.advance(&owner.feed, &owner.id, resident, Some(ready))?;
                Ok(match next {
                    Some(next) => Continue((owner, pass, next)),
                    None => {
                        // Release the flight before unlocking the queue, so an
                        // arriving enqueue cannot miss this final recheck.
                        drop(owner);
                        Break(pass.results)
                    }
                })
            })
        })
        .await
        .map_err(internal)??;
        match step {
            Break(rows) => return Ok(rows),
            Continue(state) => (owner, pass, request) = state,
        }
    }
}

impl Feed {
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
            let mut pass = Pass::default();
            let Some(request) = pass.advance(self, id, resident, None)? else {
                return Ok(Started::Done(pass.results));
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
                .map(watch::Sender::subscribe)
                .collect::<Vec<_>>()
        };
        for mut done in pending {
            let _ = done.changed().await;
        }
    }
}
