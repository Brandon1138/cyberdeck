//! Writable activity endpoints share the recorder recovered by lifecycle startup.
use super::{invalid, sessions::Schema};
use crate::{
    jsjson,
    projection::{context::ReadContext, sessions::valid_uuid, shared::Cache},
    protocol::{MethodResult, RpcError},
    server::MethodRegistry,
    store::{ActivityRecorder, AgentActivityStore, StoreError},
};
use futures::channel::oneshot;
use serde_json::{Value, json, value::RawValue};
use std::{borrow::Cow, sync::Arc};
use uuid::Uuid;

// Dispatch supplies raw, syntactically valid JSON. Store-level callers
// may still pass the already decoded inputs used by the parity oracle.
pub trait PinParams {
    fn source(&self) -> Result<Cow<'_, str>, RpcError>;
}
impl PinParams for RawValue {
    fn source(&self) -> Result<Cow<'_, str>, RpcError> {
        Ok(Cow::Borrowed(self.get()))
    }
}
impl PinParams for Box<RawValue> {
    fn source(&self) -> Result<Cow<'_, str>, RpcError> {
        self.as_ref().source()
    }
}
impl PinParams for Value {
    fn source(&self) -> Result<Cow<'_, str>, RpcError> {
        jsjson::stringify(self)
            .map(Cow::Owned)
            .map_err(params::invalid_json)
    }
}

mod params {
    use super::*;
    pub(super) fn invalid_json(e: serde_json::Error) -> RpcError {
        RpcError::new("INVALID_REQUEST", e.to_string())
    }
    fn wrong(path: Option<&str>, expected: &str, value: Option<&str>) -> Value {
        let received = match value {
            None => "undefined",
            Some("null") => "null",
            Some("true" | "false") => "boolean",
            Some(s) if s.starts_with('[') => "array",
            Some(s) if s.starts_with('{') => "object",
            Some(s) if s.starts_with('"') => "string",
            Some(s) if s.parse::<f64>().is_ok_and(f64::is_infinite) => {
                if s.starts_with('-') {
                    "-Infinity"
                } else {
                    "Infinity"
                }
            }
            _ => "number",
        };
        json!({"expected":expected,"code":"invalid_type","path":path.as_slice(),
        "message":format!("Invalid input: expected {expected}, received {received}")})
    }
    pub(super) fn parse(raw: &(impl PinParams + ?Sized)) -> Result<(String, bool), RpcError> {
        let p = raw.source()?;
        if !p.starts_with('{') {
            return Err(invalid(&[wrong(None, "object", Some(&p))]));
        }
        // Never materialize unknown values or feed 1e400 through serde's
        // finite number decoder before Zod has classified each field.
        let obj: indexmap::IndexMap<jsjson::Key, &RawValue> =
            jsjson::raw(&p).map_err(invalid_json)?;
        let field = |key: &str| obj.get(key).map(|v| v.get());
        let mut issues = Vec::new();
        let run = field("runId")
            .filter(|s| s.starts_with('"'))
            .map(jsjson::string)
            .transpose()
            .map_err(invalid_json)?;
        match run.as_deref() {
            None => issues.push(wrong(Some("runId"), "string", field("runId"))),
            Some(s) if !valid_uuid(s) => issues.push(
                json!({"origin":"string","code":"invalid_format","format":"uuid",
                "pattern":jsjson::UUID_PATTERN,"path":["runId"],"message":"Invalid UUID"}),
            ),
            _ => {}
        }
        let pinned = match field("pinned") {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        };
        if pinned.is_none() {
            issues.push(wrong(Some("pinned"), "boolean", field("pinned")));
        }
        let mut extras: Vec<_> = obj
            .keys()
            .map(|key| key.0.as_str())
            .filter(|k| !matches!(*k, "runId" | "pinned"))
            .collect();
        // JS enumerates canonical array indices before ordinary keys.
        extras.sort_by_key(|key| {
            key.parse::<u32>()
                .ok()
                .filter(|n| n.to_string() == *key)
                .unwrap_or(u32::MAX)
        });
        if !extras.is_empty() {
            let label = if extras.len() == 1 { "key" } else { "keys" };
            let keys = extras
                .iter()
                .map(|k| format!("\"{k}\""))
                .collect::<Vec<_>>()
                .join(", ");
            issues.push(json!({"code":"unrecognized_keys","keys":extras,"path":[],
                 "message":format!("Unrecognized {label}: {keys}")}));
        }
        match (run, pinned) {
            (Some(id), Some(pin)) if issues.is_empty() => Ok((id, pin)),
            _ => Err(invalid(&issues)),
        }
    }
}

fn error(e: StoreError) -> RpcError {
    let code = match &e {
        StoreError::Io(e) => e
            .raw_os_error()
            .map(|n| format!("{:?}", nix::errno::Errno::from_raw(n))),
        StoreError::Diagnostic { code, .. } => Some((*code).to_owned()),
        _ => None,
    };
    RpcError::new(
        code.unwrap_or_else(|| "INTERNAL_ERROR".into()),
        e.to_string(),
    )
}

pub fn pin(
    store: Option<&mut AgentActivityStore>,
    raw: &(impl PinParams + ?Sized),
) -> MethodResult {
    let (run, pinned) = params::parse(raw)?;
    let store = store.ok_or_else(|| RpcError::new("INTERNAL_ERROR", "ACTIVITY_PIN_UNAVAILABLE"))?;
    store.pin(&run, pinned).map_err(error)?;
    Ok(json!({"runId":run,"pinned":pinned}))
}

pub(super) const READ_METHODS: &[&str] =
    &["activity.read", "activity.readSession", "activity.health"];
const PIN: &str = "activity.pin";

fn read(store: &mut AgentActivityStore, method: &str, params: &RawValue) -> MethodResult {
    let events = match method {
        "activity.read" => {
            let p = Schema::Activity.parse(params)?;
            store.read(&p.id, p.after, p.limit)
        }
        "activity.readSession" => {
            let p = Schema::ActivitySession.parse(params)?;
            store.read_session(&p.id, p.after, p.limit)
        }
        _ => unreachable!("only activity reads are registered here"),
    }
    .map_err(error)?;
    page(store, events)
}

fn page(store: &AgentActivityStore, events: Vec<Value>) -> MethodResult {
    // As in activity-methods.ts, sample health after the page (which may recover).
    let mut page = json!({});
    page["events"] = Value::Array(events);
    page["health"] = store.health().map_err(error)?;
    Ok(page)
}

// Only remember a validated empty lookup. Populated pages must always
// verify the journal frames. Even a hit samples fresh pin and gap counters.
struct EmptyPoll {
    method: &'static str,
    params: Box<RawValue>,
    revision: (Uuid, u64, u64),
}

#[derive(PartialEq)]
enum Access {
    Inline,
    Blocking,
}

fn poll_page(
    store: &mut AgentActivityStore,
    last: &mut Option<EmptyPoll>,
    method: &'static str,
    params: &RawValue,
    access: Access,
) -> Option<MethodResult> {
    if method == "activity.health" {
        return Some(store.health().map_err(error));
    }
    if let Some(hit) = last
        && hit.method == method
        && hit.params.get() == params.get()
        && Some(hit.revision) == store.page_revision()
    {
        return Some(page(store, vec![]));
    }
    if access == Access::Inline {
        return None;
    }
    let result = read(store, method, params);
    if params.get().len() <= 512
        && let Ok(value) = &result
        && value["events"].as_array().is_some_and(Vec::is_empty)
        && let Some(revision) = store.page_revision()
    {
        *last = Some(EmptyPoll {
            method,
            params: params.to_owned(),
            revision,
        });
    }
    Some(result)
}

fn disabled(dropped: u64, method: &str, params: &RawValue) -> MethodResult {
    let health = || json!({"degraded":true,"dropped":dropped,"retained":0,"uncertain":true});
    match method {
        "activity.health" => Ok(health()),
        "activity.read" => {
            Schema::Activity.parse(params)?;
            Ok(json!({"events":[],"health":health()}))
        }
        "activity.readSession" => {
            Schema::ActivitySession.parse(params)?;
            Err(RpcError::new(
                "INTERNAL_ERROR",
                "ACTIVITY_SESSION_CAPTURE_UNAVAILABLE",
            ))
        }
        PIN => pin(None, params),
        _ => unreachable!(),
    }
}

type Reply = oneshot::Sender<MethodResult>;
type Writer = Box<dyn FnMut(&'static str, &RawValue, Access) -> Option<MethodResult> + Send>;

// Exactly one owner is either parked here or draining the FIFO. Enqueue
// synchronously during dispatch, before scheduling any blocking work.
struct ActivityQueue {
    idle: Option<Writer>,
    pending: std::collections::VecDeque<(&'static str, Box<RawValue>, Reply)>,
    replies: std::collections::HashMap<Uuid, oneshot::Receiver<()>>,
}

// FuturesUnordered may poll an already completed second job before the
// first one's waker runs. Gate replies per connection, never the writer.
struct ReplyTurn {
    queue: Arc<parking_lot::Mutex<ActivityQueue>>,
    connection: Uuid,
    done: oneshot::Sender<()>,
}
impl Drop for ReplyTurn {
    fn drop(&mut self) {
        let mut state = self.queue.lock();
        if state
            .replies
            .get(&self.connection)
            .is_some_and(|r| self.done.is_connected_to(r))
        {
            state.replies.remove(&self.connection);
        }
        // Dropping done also releases the next reply on cancellation.
    }
}

impl ActivityQueue {
    fn new(
        writer: impl FnMut(&'static str, &RawValue, Access) -> Option<MethodResult> + Send + 'static,
    ) -> Arc<parking_lot::Mutex<Self>> {
        Arc::new(parking_lot::Mutex::new(Self {
            idle: Some(Box::new(writer)),
            pending: Default::default(),
            replies: Default::default(),
        }))
    }

    fn submit(
        queue: &Arc<parking_lot::Mutex<Self>>,
        connection: Uuid,
        method: &'static str,
        params: Box<RawValue>,
    ) -> impl Future<Output = MethodResult> + use<> {
        let (reply, result) = oneshot::channel();
        let mut state = queue.lock();
        let (done, next) = oneshot::channel();
        let previous = state.replies.insert(connection, next);
        let turn = ReplyTurn {
            queue: queue.clone(),
            connection,
            done,
        };
        // Never jump ahead of a queued page, recovery or pin.
        if method != PIN
            && let Some(writer) = state.idle.as_mut()
            && let Some(answer) = writer(method, &params, Access::Inline)
        {
            let _ = reply.send(answer);
        } else {
            state.pending.push_back((method, params, reply));
            if let Some(mut writer) = state.idle.take() {
                let queue = queue.clone();
                tokio::task::spawn_blocking(move || {
                    loop {
                        let mut state = queue.lock();
                        let Some((method, params, reply)) = state.pending.pop_front() else {
                            state.idle = Some(writer);
                            return;
                        };
                        drop(state);
                        // Send before starting the next operation. A disconnected
                        // client cannot cancel admitted writes or stall the queue.
                        let answer = writer(method, &params, Access::Blocking)
                            .expect("blocking writer completes every request");
                        let _ = reply.send(answer);
                    }
                });
            }
        }
        async move {
            let _turn = turn;
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            result
                .await
                .map_err(|_| RpcError::new("INTERNAL_ERROR", "Request failed"))?
        }
    }
}

pub(crate) fn register(
    registry: &mut MethodRegistry,
    ctx: Arc<ReadContext>,
    store: impl Into<ActivityRecorder>,
    lock: Arc<impl Send + Sync + 'static>,
) {
    let shared = registry.reads(ctx);

    let queue = activity_queue(shared, store, lock);
    for method in std::iter::once(PIN).chain(READ_METHODS.iter().copied()) {
        let queue = queue.clone();
        registry.register(
            method,
            move |connection: crate::server::Connection, params: Box<RawValue>| {
                ActivityQueue::submit(&queue, connection.id, method, params)
            },
        );
    }
}

fn activity_queue(
    shared: Arc<crate::projection::shared::Shared>,
    store: impl Into<ActivityRecorder>,
    lock: Arc<impl Send + Sync + 'static>,
) -> Arc<parking_lot::Mutex<ActivityQueue>> {
    *shared.coordination.activity.lock() = Some(store.into());
    let mut empty = None;
    ActivityQueue::new(move |method, params, access| {
        let mut store = match access {
            Access::Inline => shared.coordination.activity.try_lock()?,
            Access::Blocking => shared.coordination.activity.lock(),
        };
        // Keep broker exclusion through the final fsync even on disconnect.
        let _guard = &lock;
        let store = match store.as_mut().expect("registered with recorder") {
            ActivityRecorder::Available(store) => store,
            ActivityRecorder::Disabled { dropped } => {
                if method != "activity.health" && access == Access::Inline {
                    return None;
                }
                return Some(disabled(*dropped, method, params));
            }
        };
        if method != PIN {
            return poll_page(store, &mut empty, method, params, access);
        }
        Some(pin(Some(store), params).inspect(|_| shared.invalidate(Cache::Activity)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::sessions::Sessions;
    use futures::{StreamExt, stream::FuturesUnordered};

    fn expected() -> Value {
        jsjson::parse(include_str!("../../tests/oracles/p2-startup/fixes.json")).unwrap()["pins"]
            .take()
    }
    fn request(id: &str, pinned: bool) -> Box<RawValue> {
        RawValue::from_string(jsjson::stringify(&json!({"runId":id, "pinned":pinned})).unwrap())
            .unwrap()
    }

    #[tokio::test]
    async fn warm_health_and_both_pages_follow_durable_pin_and_unpin() {
        let home = tempfile::tempdir().unwrap();
        let ctx = Arc::new(ReadContext {
            state_dir: home.path().to_owned(),
        });
        let store = AgentActivityStore::open_writable(&home.path().join("activity")).unwrap();
        let sessions = Sessions::open(ctx).unwrap();
        let queue = activity_queue(sessions.shared.clone(), Some(store), Arc::new(()));
        let replay = sessions.shared.generation(Cache::Replay);
        let pins = expected();
        let id = pins["runId"].as_str().unwrap();
        for (i, snapshot) in pins["snapshots"].as_array().unwrap().iter().enumerate() {
            if i != 0 {
                let reply = ActivityQueue::submit(&queue, Uuid::nil(), PIN, request(id, i == 1))
                    .await
                    .unwrap();
                assert_eq!(reply, json!({"runId":id,"pinned":i == 1}));
            }
            assert_eq!(sessions.shared.generation(Cache::Replay), replay);
            let health = sessions.activity(None).unwrap();
            let page = |session| sessions.activity(Some((id, session, 0, 100))).unwrap();
            assert_eq!(
                json!([
                    health["pinned"],
                    page(false)["health"]["pinned"],
                    page(true)["health"]["pinned"]
                ]),
                *snapshot
            );
        }
    }

    #[tokio::test]
    async fn delayed_first_pin_preserves_pipeline_replies_and_final_bytes() {
        let root = tempfile::tempdir().unwrap();
        let mut store = AgentActivityStore::open_writable(root.path()).unwrap();
        let pins = expected();
        let id = pins["runId"].as_str().unwrap();
        let (entered, waiting) = oneshot::channel();
        let mut first = Some(entered);
        let (release, barrier) = std::sync::mpsc::channel();
        let queue = ActivityQueue::new(move |_, raw, _| {
            if let Some(entered) = first.take() {
                entered.send(()).unwrap();
                barrier
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .unwrap();
            }
            Some(pin(Some(&mut store), raw))
        });
        let mut replies = FuturesUnordered::new();
        let enqueue = |i| {
            let job = ActivityQueue::submit(&queue, Uuid::nil(), PIN, request(id, i % 2 == 1));
            async move { (i, job.await.unwrap()) }
        };
        let first = enqueue(1);
        waiting.await.unwrap();
        let jobs = std::iter::once(first)
            .chain((2..=16).map(enqueue))
            .collect::<Vec<_>>();
        // Reverse polling order independently from request admission.
        replies.extend(jobs.into_iter().rev());
        assert!(futures::poll!(replies.next()).is_pending());
        assert!(!root.path().join("activity-pins.json").exists());
        release.send(()).unwrap();
        let mut order = Vec::new();
        while let Some((i, result)) = replies.next().await {
            assert_eq!(result, json!({"runId":id, "pinned":i % 2 == 1}));
            order.push(i);
        }
        assert_eq!(json!(order), pins["order"]);
        assert!(queue.lock().replies.is_empty());
        assert_eq!(
            std::fs::read_to_string(root.path().join("activity-pins.json")).unwrap(),
            pins["bytes"]
        );
    }
}

#[cfg(test)]
mod read_tests;

#[cfg(test)]
mod latency;
