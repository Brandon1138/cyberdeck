//! One watcher per interested connection. No unsolicited initial frame:
//! Fleet returns an acknowledgement, local subscribe returns the snapshot.
use super::{Model, Sessions};
use crate::{protocol::ServerFrame, server::Connection};
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc};
use tokio::time::{Duration, Instant, sleep_until};
use uuid::Uuid;

const INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default)]
struct Subscription {
    active: bool,
    generation: u64,
}
impl Subscription {
    fn set(&mut self, active: bool) {
        if self.active != active {
            self.generation += 1;
            self.active = active;
        }
    }
    fn current(&self) -> Option<u64> {
        self.active.then_some(self.generation)
    }
}

pub(super) struct Client {
    pub retained: Mutex<Option<String>>,
    fleet: Mutex<Subscription>,
    rpc: tokio::sync::watch::Sender<u64>,
    local: Mutex<Subscription>,
}
impl Default for Client {
    fn default() -> Self {
        Self {
            retained: Mutex::default(),
            fleet: Mutex::default(),
            local: Mutex::default(),
            rpc: tokio::sync::watch::channel(0).0,
        }
    }
}
impl Client {
    pub fn fleet(&self, on: bool) {
        self.fleet.lock().set(on);
        if !on {
            *self.retained.lock() = None
        }
    }
    pub fn local(&self, on: bool) {
        self.local.lock().set(on);
    }
}

#[derive(Default, Clone)]
pub(crate) struct Clients(Arc<Mutex<HashMap<Uuid, Arc<Client>>>>);
impl Clients {
    // The blocking owner outlives a cancelled connection or join waiter.
    pub(super) fn dispatch(
        &self,
        method: &str,
        work: impl FnOnce() -> super::MethodResult,
    ) -> super::MethodResult {
        let result = work();
        if result.is_ok() && super::WRITE_METHODS.contains(&method) {
            self.invalidate();
        }
        result
    }
    // Successful matching RPCs invalidate Fleet only. They are not session
    // bus updates and must not increment the local-worker telemetry cursor.
    pub(crate) fn invalidate(&self) {
        for client in self.0.lock().values() {
            if let Some(generation) = client.fleet.lock().current() {
                client.rpc.send_replace(generation);
            }
        }
    }
    pub(super) fn model(
        &self,
        sessions: Arc<Sessions>,
        connection: Connection,
        writers: Option<Arc<super::Writers>>,
    ) -> Model {
        let mut clients = self.0.lock();
        if let Some(client) = clients.get(&connection.id) {
            return Model {
                sessions,
                client: client.clone(),
                writers,
            };
        }
        let model = Model {
            writers,
            ..Model::new(sessions)
        };
        clients.insert(connection.id, model.client.clone());
        let registry = self.clone();
        let observer = model.clone();
        let updates = model.sessions.updates();
        let rpc = model.client.rpc.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                _=connection.closed()=>{},
                _=observe(observer,updates,rpc,|frame| {let _=connection.try_push(frame);})=>{},
            }
            registry.0.lock().remove(&connection.id);
        });
        model
    }
}

async fn wait_until(next: Option<(Instant, u64)>) {
    if let Some((at, _)) = next {
        sleep_until(at).await
    } else {
        std::future::pending::<()>().await
    }
}

async fn observe(
    model: Model,
    mut changes: tokio::sync::watch::Receiver<u64>,
    mut rpc: tokio::sync::watch::Receiver<u64>,
    mut push: impl FnMut(ServerFrame),
) {
    let mut fleet = None;
    let mut local = None;
    let mut last_local = None;
    loop {
        tokio::select! {
            biased;
            _=wait_until(fleet)=>{
                if let Some((_,generation))=fleet.take()
                    && model.client.fleet.lock().current()==Some(generation) {
                    push(ServerFrame::FleetInvalidated);
                }
            }
            _=wait_until(local)=>{
                if let Some((_,generation))=local.take()
                    && model.client.local.lock().current()==Some(generation) {
                    let cursor=*changes.borrow();
                    let reader=model.clone();
                    if let Ok(Ok(snapshot))=tokio::task::spawn_blocking(move||{
                        reader.sessions.local_snapshot(cursor).map_err(super::store_error)
                    }).await
                        && model.client.local.lock().current()==Some(generation) {
                        push(ServerFrame::LocalWorkerTelemetry{snapshot});
                        last_local=Some((Instant::now(),generation));
                    }
                }
            }
            Ok(())=rpc.changed()=>{
                let generation=*rpc.borrow_and_update();
                if model.client.fleet.lock().current()==Some(generation)
                    && fleet.is_none_or(|(_,old)|old!=generation) {
                    fleet=Some((Instant::now()+INTERVAL,generation));
                }
            }
            result=changes.changed()=>{
                if result.is_err(){break}
                let now=Instant::now();
                if let Some(generation)=model.client.fleet.lock().current()
                    && fleet.is_none_or(|(_,old)|old!=generation) {
                    fleet=Some((now+INTERVAL,generation));
                }
                if let Some(generation)=model.client.local.lock().current() {
                    let at=match last_local {
                        Some((at,old)) if old==generation=>now.max(at+INTERVAL),
                        _=>now,
                    };
                    local=Some((at,generation));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::context::ReadContext;
    use tokio::{sync::mpsc, time::timeout};

    #[tokio::test]
    async fn pushes_only_for_changes_and_cancels_pending_invalidations() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(
            Sessions::open(Arc::new(ReadContext {
                state_dir: dir.path().to_owned(),
            }))
            .unwrap(),
        );
        let model = Model::new(sessions.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        model.client.fleet(true);
        model.client.local(true);
        let task = tokio::spawn(observe(
            model.clone(),
            sessions.updates(),
            model.client.rpc.subscribe(),
            move |frame| tx.send(frame).unwrap(),
        ));
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());
        sessions.session_updated();
        let first = timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(first,ServerFrame::LocalWorkerTelemetry{snapshot} if snapshot["cursor"]==1)
        );
        model.client.fleet(false);
        model.client.local(false);
        sessions.session_updated();
        assert!(timeout(INTERVAL * 2, rx.recv()).await.is_err());
        model.client.fleet(true);
        sessions.session_updated();
        assert_eq!(
            timeout(Duration::from_secs(3), rx.recv()).await.unwrap(),
            Some(ServerFrame::FleetInvalidated)
        );
        task.abort();
    }

    #[tokio::test]
    async fn cancelled_waiter_cannot_suppress_committed_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(
            Sessions::open(Arc::new(ReadContext {
                state_dir: dir.path().to_owned(),
            }))
            .unwrap(),
        );
        let clients = Clients::default();
        let model = Model::writable(sessions);
        let subscriber = Arc::new(Client::default());
        subscriber.fleet(true);
        clients.0.lock().insert(Uuid::new_v4(), subscriber.clone());
        let mut notifications = subscriber.rpc.subscribe();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let waiter = tokio::spawn(super::super::blocking(move || {
            clients.dispatch("fleet.nvimLayout.set", || {
                entered.send(()).unwrap();
                paused.recv().unwrap();
                super::super::handle(
                    &model,
                    "fleet.nvimLayout.set",
                    &serde_json::json!({"enabled":false}),
                )
            })
        }));
        started.await.unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(!notifications.has_changed().unwrap());
        resume.send(()).unwrap();
        timeout(Duration::from_secs(5), notifications.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(dir.path().join("ui/fleet-preferences.jsonl").exists());
    }

    #[tokio::test]
    async fn successful_rpc_invalidations_coalesce_without_telemetry() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(
            Sessions::open(Arc::new(ReadContext {
                state_dir: dir.path().to_owned(),
            }))
            .unwrap(),
        );
        let clients = Clients::default();
        let model = Model::new(sessions.clone());
        clients
            .0
            .lock()
            .insert(Uuid::new_v4(), model.client.clone());
        model.client.fleet(true);
        model.client.local(true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(observe(
            model.clone(),
            sessions.updates(),
            model.client.rpc.subscribe(),
            move |event| tx.send(event).unwrap(),
        ));
        clients.invalidate();
        clients.invalidate();
        assert_eq!(
            timeout(Duration::from_secs(3), rx.recv()).await.unwrap(),
            Some(ServerFrame::FleetInvalidated)
        );
        clients.invalidate();
        model.client.fleet(false);
        model.client.fleet(true);
        assert!(timeout(INTERVAL * 2, rx.recv()).await.is_err());
        assert_eq!(sessions.cursor(), 0);
        task.abort();
    }
}
