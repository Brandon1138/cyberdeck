//! Per-connection attachment ownership. The existing Fleet observer and
//! retained base stay installed. Its inputs are SessionCore::observe (including
//! the 16 ms output bus) and Clients::invalidate, never a Fleet projection.
use super::*;
use crate::runtime::{RuntimeEvent, SessionUpdate, Sink, Subscription};
use std::collections::{HashMap, VecDeque};
use tokio::{
    sync::{mpsc::error::TrySendError, oneshot, watch},
    time::{Duration, Instant, sleep, sleep_until},
};
use uuid::Uuid;

type Tail = oneshot::Receiver<()>;
pub(super) struct Turn(Option<Tail>, oneshot::Sender<()>);
impl Turn {
    pub async fn wait(self) -> oneshot::Sender<()> {
        if let Some(prev) = self.0 {
            let _ = prev.await;
        }
        self.1
    }
}
#[derive(Default, Clone)]
pub(super) struct Peers(Arc<Mutex<HashMap<Uuid, Arc<Peer>>>>);

struct Attachment {
    token: Arc<()>,
    mode: AttachmentMode,
    identity: Option<String>,
}
pub(super) struct Peer {
    connection: Connection,
    client: String,
    attachments: Mutex<HashMap<String, Attachment>>,
    tail: Mutex<Option<Tail>>,
    pending: Mutex<Overflow>,
}

impl Peers {
    pub fn enter(&self, connection: &Connection, core: &Arc<SessionCore>) -> (Arc<Peer>, Turn) {
        let mut peers = self.0.lock();
        let peer = peers.entry(connection.id).or_insert_with(|| {
            let peer = Arc::new(Peer {
                connection: connection.clone(),
                client: connection.id.to_string(),
                attachments: Default::default(),
                tail: Default::default(),
                pending: Default::default(),
            });
            let map = self.clone();
            let connection = connection.clone();
            let core = Arc::downgrade(core);
            tokio::spawn(async move {
                connection.closed().await;
                let Some(peer) = map.0.lock().remove(&connection.id) else {
                    return;
                };
                let _last = peer.enter().wait().await;
                let Some(core) = core.upgrade() else { return };
                // Include watchers retained by the registry after a rejected
                // upgrade. The wire context no longer identifies those.
                let ids = std::mem::take(&mut *peer.attachments.lock());
                if let Err(error) = core.registry().release_client(&peer.client).await {
                    tracing::warn!(code = error.code, "Client release failed");
                    // A failed append for one session must not strand other controllers.
                    for id in ids.keys() {
                        let _ = core.registry().detach(id, &peer.client).await;
                    }
                }
            });
            peer
        });
        (peer.clone(), peer.enter())
    }
}
impl Peer {
    pub fn id(&self) -> &str {
        &self.client
    }
    fn enter(&self) -> Turn {
        let (done, next) = oneshot::channel();
        Turn(self.tail.lock().replace(next), done)
    }
    pub fn mode(&self, id: &str) -> Option<AttachmentMode> {
        self.attachments.lock().get(id).map(|a| a.mode)
    }
    pub fn identity(&self, id: &str) -> Option<String> {
        self.attachments.lock().get(id)?.identity.clone()
    }
    pub fn remove(&self, id: &str) {
        self.attachments.lock().remove(id);
    }
    pub fn attach(
        self: &Arc<Self>,
        id: &str,
        mode: AttachmentMode,
        identity: Option<String>,
    ) -> Sink {
        let token = Arc::new(());
        self.attachments.lock().insert(
            id.into(),
            Attachment {
                token: token.clone(),
                mode,
                identity,
            },
        );
        let peer = Arc::downgrade(self);
        let id = id.to_owned();
        Arc::new(move |event| {
            let Some(peer) = peer.upgrade() else { return };
            // The registry selects recipients. A rejected watch -> control
            // upgrade drops the wire mode, but TS keeps the original watcher.
            // An older terminal callback cannot clear a newer attachment.
            if !matches!(event, RuntimeEvent::Output(_)) {
                let mut active = peer.attachments.lock();
                if active
                    .get(&id)
                    .is_some_and(|a| Arc::ptr_eq(&a.token, &token))
                {
                    active.remove(&id);
                }
            }
            peer.push(push_frame(&id, event));
        })
    }

    fn push(self: &Arc<Self>, frame: ServerFrame) {
        let mut queue = self.pending.lock();
        if !queue.frames.is_empty() {
            queue.offer(frame);
            return;
        }
        let Err(TrySendError::Full(frame)) = self.connection.try_push(frame) else {
            return;
        };
        queue.offer(frame);
        let peer = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _=peer.connection.closed()=>break,
                    _=sleep(Duration::from_millis(4))=>{}
                }
                let mut queue = peer.pending.lock();
                while let Some(frame) = queue.frames.pop_front() {
                    let size = weight(&frame);
                    if let Err(TrySendError::Full(frame)) = peer.connection.try_push(frame) {
                        queue.frames.push_front(frame);
                        break;
                    }
                    queue.bytes -= size;
                }
                if queue.frames.is_empty() {
                    break;
                }
            }
        });
    }
}
fn push_frame(id: &str, event: RuntimeEvent) -> ServerFrame {
    let session_id = id.to_owned();
    match event {
        RuntimeEvent::Output(bytes) => ServerFrame::Output {
            session_id,
            data: STANDARD.encode(bytes),
        },
        RuntimeEvent::Exit(exit) => ServerFrame::SessionEnded {
            session_id,
            exit_code: exit.exit_code.into(),
        },
        RuntimeEvent::Failed(error) => ServerFrame::SessionFailed {
            session_id,
            code: error.code.into(),
            message: error.message,
        },
    }
}
fn weight(frame: &ServerFrame) -> usize {
    match frame {
        ServerFrame::Output { data, .. } => data.len(),
        ServerFrame::SessionFailed { message, .. } => message.len(),
        _ => 0,
    }
}

// socket.write in Node buffers terminal bytes even past its high water mark.
// Keep transient bursts ordered without ever awaiting in an output callback.
// Bound a permanently stalled peer and signal a replay gap explicitly.
#[derive(Default)]
struct Overflow {
    frames: VecDeque<ServerFrame>,
    bytes: usize,
}
impl Overflow {
    fn offer(&mut self, frame: ServerFrame) {
        let size = weight(&frame);
        if self.frames.len() >= 256 || self.bytes + size > 1024 * 1024 {
            self.frames.clear();
            self.bytes = 0;
            self.frames
                .push_back(ServerFrame::ProtocolError(RpcError::new(
                    "SESSION_BUSY",
                    "Session output overflow; reattach for replay",
                )));
        }
        if size <= 1024 * 1024 {
            self.frames.push_back(frame);
            self.bytes += size;
        }
    }
}

// LocalWorkerControlService owns a separate cursor. Budget changes and
// successful commands publish here without inventing a registry transition
// or invalidating Fleet. No snapshots are retained while a timer is armed.
pub(super) struct Local {
    pub sessions: Arc<Sessions>,
    changes: watch::Sender<u64>,
    listeners: Mutex<HashMap<Uuid, watch::Sender<()>>>,
    _subscription: Subscription,
}
impl Local {
    pub fn install(registry: &mut MethodRegistry, sessions: Arc<Sessions>) -> Arc<Self> {
        let changes = watch::channel(0u64).0;
        let cursor = changes.clone();
        let runtime = registry.runtime().expect("live registry");
        let subscription = runtime.bus.subscribe(move |e| {
            if matches!(e, SessionUpdate::Session(_)) {
                cursor.send_modify(|v| *v += 1);
            }
        });
        let owner = Arc::new(Self {
            sessions,
            changes,
            listeners: Default::default(),
            _subscription: subscription,
        });
        for name in [
            "local.worker.v1.snapshot",
            "local.worker.v1.subscribe",
            "local.worker.v1.unsubscribe",
        ] {
            let live = owner.clone();
            registry.wrap_read(name, move |_| {
                Box::new(move |connection: Connection, raw: Box<RawValue>| {
                    let live = live.clone();
                    async move {
                        let validate = || Schema::Local.parse(&raw);
                        if raw.get().len() > 4096 {
                            writers::spawn(move || Schema::Local.parse(&raw))
                                .await
                                .map_err(internal)??;
                        } else {
                            validate()?;
                        }
                        if name == "local.worker.v1.unsubscribe" {
                            live.listeners.lock().remove(&connection.id);
                            return Ok(json!({"schemaVersion":1,"subscribed":false}));
                        }
                        if name == "local.worker.v1.subscribe" {
                            live.subscribe(connection);
                        }
                        let cursor = *live.changes.borrow();
                        live.snapshot(cursor).await
                    }
                })
            });
        }
        owner
    }
    pub fn publish(&self) {
        self.changes.send_modify(|n| *n += 1)
    }
    async fn snapshot(&self, cursor: u64) -> MethodResult {
        let sessions = self.sessions.clone();
        let project = writers::spawn(move || sessions.local_reply(cursor))
            .await
            .map_err(internal)?
            .map_err(store_error)?;
        Ok(project())
    }
    fn subscribe(self: &Arc<Self>, connection: Connection) {
        let mut listeners = self.listeners.lock();
        if listeners.contains_key(&connection.id) {
            return;
        }
        let (stop, mut cancelled) = watch::channel(());
        listeners.insert(connection.id, stop);
        let live = self.clone();
        let mut updates = self.changes.subscribe();
        let initial = *updates.borrow_and_update();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _=cancelled.changed()=>{},
                _=connection.closed()=>{},
                _=live.observe(&connection,&mut updates,initial)=>{},
            }
            // A simultaneous unsubscribe/resubscribe owns a different sender.
            let mut listeners = live.listeners.lock();
            if cancelled.has_changed().is_ok() {
                listeners.remove(&connection.id);
            }
        });
    }

    async fn observe(
        &self,
        conn: &Connection,
        updates: &mut watch::Receiver<u64>,
        mut cursor: u64,
    ) {
        let mut next = Instant::now();
        while updates.wait_for(|&v| v > cursor).await.is_ok() {
            // TS emits the first update synchronously and holds only the
            // latest subsequent one until the timer fires. A pair of
            // back-to-back budget and command updates must not skip the first.
            if next > Instant::now() {
                sleep_until(next).await;
                cursor = *updates.borrow_and_update();
            } else {
                cursor += 1;
            }
            let Ok(snapshot) = self.snapshot(cursor).await else {
                cursor = *updates.borrow_and_update();
                continue;
            };
            let mut frame = ServerFrame::LocalWorkerTelemetry { snapshot };
            loop {
                match conn.try_push(frame) {
                    Ok(()) => break,
                    Err(TrySendError::Closed(_)) => return,
                    Err(TrySendError::Full(pending)) => {
                        frame = pending;
                        sleep(Duration::from_millis(10)).await;
                        if *updates.borrow() > cursor {
                            break;
                        }
                    }
                }
            }
            next = Instant::now() + Duration::from_millis(100);
        }
    }
}
