use crate::BrokerError;
use crate::paths::AppPaths;
use crate::projection::{context::ReadContext, shared::Shared};
use crate::protocol::{ClientFrame, MethodResult, RpcError, ServerFrame};
use futures::future::BoxFuture;
use serde_json::{json, value::RawValue};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::mpsc;
use uuid::Uuid;

const PUSH_CAPACITY: usize = 16;

/// A method can keep this handle for a subscription. Pushes share the connection's
/// single writer with RPC replies. A slow reader must not grow a queue indefinitely.
#[derive(Clone)]
pub struct Connection {
    pub id: Uuid,
    pub(crate) operator_peer: Option<u32>,
    events: mpsc::Sender<ServerFrame>,
}

impl Connection {
    pub(crate) fn new() -> (Self, mpsc::Receiver<ServerFrame>) {
        let (events, rx) = mpsc::channel(PUSH_CAPACITY);
        (
            Self {
                id: Uuid::new_v4(),
                operator_peer: None,
                events,
            },
            rx,
        )
    }

    pub fn try_push(
        &self,
        frame: ServerFrame,
    ) -> Result<(), mpsc::error::TrySendError<ServerFrame>> {
        self.events.try_send(frame)
    }

    pub async fn closed(&self) {
        self.events.closed().await;
    }
}

pub trait Method: Send + Sync {
    fn call(&self, connection: Connection, params: Box<RawValue>) -> BoxFuture<'_, MethodResult>;
}

impl<F, Fut> Method for F
where
    F: Fn(Connection, Box<RawValue>) -> Fut + Send + Sync,
    Fut: Future<Output = MethodResult> + Send + 'static,
{
    fn call(&self, connection: Connection, params: Box<RawValue>) -> BoxFuture<'_, MethodResult> {
        Box::pin(self(connection, params))
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only: build the writable composition without the production executor.
    pub(crate) static SKIP_EXECUTION_INSTALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub struct MethodRegistry {
    reads: Option<Arc<Shared>>,
    pub(crate) session_core: Option<Arc<crate::methods::sessions::core::SessionCore>>,
    /// Writable mode only: owner of raw input/resize/detach frames for live attachments.
    session_io: Option<Arc<crate::methods::session_io::SessionIo>>,

    pub(super) job_order: parking_lot::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    pub(crate) fleet_clients: crate::methods::sessions::Clients,
    methods: HashMap<&'static str, Box<dyn Method>>,
    /// Writable mode only: the notification feed the lifecycle starts and stops.
    pub(crate) feed: Option<Arc<crate::methods::notify::Feed>>,
    pub(crate) matters: Option<crate::methods::matters::Handle>,
}

impl MethodRegistry {
    pub(crate) fn reads(&mut self, ctx: Arc<ReadContext>) -> Arc<Shared> {
        let shared = self.reads.get_or_insert_with(|| Shared::new(ctx.clone()));
        assert_eq!(
            shared.ctx.state_dir, ctx.state_dir,
            "mixed state roots in registry"
        );
        shared.clone()
    }

    /// R3 registration point, called under the broker lock before listen.
    /// Load the catalog from paths.app_state_directory, pass its active worker
    /// count to broker(), then register the store-backed handlers here.
    pub(crate) fn for_state(paths: &AppPaths, ceiling: Option<u64>) -> Result<Self, BrokerError> {
        Self::for_state_mode(paths, ceiling, false)
    }

    /// `writable` registers the Phase 2 write methods. The `--shadow` broker
    /// never obtains a writer (P2-COMMON: read-only shadow stays reachable).
    pub(crate) fn for_state_mode(
        paths: &AppPaths,
        ceiling: Option<u64>,
        writable: bool,
    ) -> Result<Self, BrokerError> {
        let owner = if writable {
            let mut catalog = crate::store::SessionStore::new(&paths.app_state_directory);
            let records = catalog.load()?;
            Some((catalog, records))
        } else {
            None
        };
        Self::for_catalog(paths, ceiling, owner, None, None)
    }

    pub fn runtime(&self) -> Option<crate::runtime::RegistryHandle> {
        self.session_core.as_ref().map(|s| s.registry().clone())
    }
    pub fn sessions(&self) -> Option<Arc<crate::methods::sessions::core::SessionCore>> {
        self.session_core.clone()
    }
    pub fn nvim(&self) -> Option<Arc<crate::nvim::NvimBindingService>> {
        self.session_core.as_ref()?.nvim()
    }
    pub(crate) fn for_catalog(
        paths: &AppPaths,
        ceiling: Option<u64>,
        owner: Option<(crate::store::SessionStore, Vec<serde_json::Value>)>,
        config: Option<serde_json::Value>,
        recorder: Option<crate::store::ActivityRecorder>,
    ) -> Result<Self, BrokerError> {
        let ctx = Arc::new(ReadContext {
            state_dir: paths.app_state_directory.clone(),
        });
        let writable = owner.is_some();
        let sessions = Arc::new(
            match &owner {
                Some((_, records)) => crate::projection::sessions::Sessions::from_retained(
                    ctx.clone(),
                    records.clone(),
                ),
                None => crate::projection::sessions::Sessions::open(ctx.clone()),
            }
            .map_err(std::io::Error::other)?,
        );
        let status = sessions.clone();
        let mut registry = Self::broker(ceiling, move || status.active_workers());
        registry.reads = Some(sessions.shared.clone());
        if writable {
            crate::methods::orchestrators::register(&mut registry, ctx.clone(), sessions.clone());
        }
        if let Some((catalog, records)) = owner {
            crate::methods::sessions::core::register(
                &mut registry,
                sessions.clone(),
                catalog,
                records,
                ceiling,
                paths.broker_socket_path.clone(),
            )?;
            registry.session_io = Some(crate::methods::session_io::register(
                &mut registry,
                sessions,
            ));
        } else {
            crate::methods::sessions::register_loaded_shadow(&mut registry, sessions);
        }
        if writable {
            use crate::methods::{control, leases, strigoi};
            let shared = registry.reads(ctx.clone());
            *shared.coordination.activity.lock() = recorder;
            let plane = control::register(&mut registry, ctx.clone());
            let core = registry.sessions().expect("writable sessions");
            let runtime = strigoi::Control::live(core, shared);
            strigoi::register_with(&mut registry, ctx.clone(), runtime);
            let nvim = registry.nvim();
            control::register_runtime(&mut registry, ctx.clone(), nvim);
            crate::methods::agents::live::register(&mut registry, ctx.clone());
            // Replaces agent.worker.events with the ACK-capable handler.
            leases::register(&mut registry, paths, |r, k| r.methods.remove(k));
            let feed = registry.feed.clone().expect("writable feed");
            let shared = registry.reads(ctx.clone());
            crate::methods::matters::register(&mut registry, shared, feed);
            let config = match config {
                Some(config) => config,
                None => crate::lifecycle::resolved_config(paths)?,
            };
            // Session-core timing tests install their own fake executor.
            #[cfg(test)]
            let skip = SKIP_EXECUTION_INSTALL.with(std::cell::Cell::get);
            #[cfg(not(test))]
            let skip = false;
            if !skip {
                plane.install_execution(&mut registry, config)?;
            }
        } else {
            crate::methods::agents::register_shadow(&mut registry, ctx);
        }
        Ok(registry)
    }

    // TS has no out-of-band hello or version negotiation. RpcClient sends
    // broker.status as its first request, including during detached startup.
    pub fn broker(
        max_concurrent_workers: Option<u64>,
        active_workers: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        let mut registry = Self {
            methods: HashMap::new(),
            reads: None,
            session_core: None,
            session_io: None,
            job_order: Default::default(),
            fleet_clients: Default::default(),
            feed: None,
            matters: None,
        };
        registry.register("broker.status", move |_, _| {
            let count = active_workers();
            async move {
                Ok(json!({
                    "healthy":true,
                    "pid":std::process::id(),
                    "workers":{"activeWorkers":count, "maxConcurrentWorkers":max_concurrent_workers}
                }))
            }
        });
        registry.register("broker.shutdown", |_, _| async {
            Ok(json!({"shuttingDown":true}))
        });
        registry
    }

    pub fn register(&mut self, name: &'static str, method: impl Method + 'static) {
        assert!(
            self.methods.insert(name, Box::new(method)).is_none(),
            "Duplicate broker method {name}"
        );
    }

    /// Decorate an installed read without changing the shadow or standalone
    /// method families. A cold read still uses the original blocking handler.
    pub(crate) fn wrap_read(
        &mut self,
        name: &'static str,
        wrap: impl FnOnce(Arc<dyn Method>) -> Box<dyn Method>,
    ) {
        if let Some(handler) = self.methods.remove(name) {
            self.methods.insert(name, wrap(handler.into()));
        }
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.methods.contains_key(name)
    }

    /// Raw (uncorrelated) frames. Writable brokers route them to the live attachment owner,
    /// which answers only on refusal; shadow keeps the read-only protocol errors.
    pub async fn control(&self, context: &Connection, frame: ClientFrame) -> Option<ServerFrame> {
        match (&self.session_io, &frame) {
            (
                Some(io),
                ClientFrame::Input { .. } | ClientFrame::Resize { .. } | ClientFrame::Detach { .. },
            ) => io.control_frame(context, frame).await,
            _ => Some(self.dispatch(context, frame).await),
        }
    }

    pub async fn dispatch(&self, context: &Connection, frame: ClientFrame) -> ServerFrame {
        match frame {
            ClientFrame::Request(request) => {
                let outcome = match self.methods.get(request.method.as_str()) {
                    Some(handler) => handler.call(context.clone(), request.params).await,
                    None => Err(RpcError::new(
                        "METHOD_NOT_FOUND",
                        format!("Unknown method {}", request.method),
                    )),
                };
                if request.method == "orchestrator.get"
                    && matches!(outcome, Ok(serde_json::Value::Null))
                {
                    return ServerFrame::OmittedResult(request.id);
                }
                ServerFrame::Response {
                    id: request.id,
                    outcome,
                }
            }
            // No control attachments can exist before the runtime port. These
            // are protocol errors, unlike the correlated session.attach RPC.
            ClientFrame::Input { .. } | ClientFrame::Resize { .. } => {
                ServerFrame::ProtocolError(RpcError::invalid_frame("Watch clients are read-only"))
            }
            ClientFrame::Detach { session_id } => ServerFrame::ProtocolError(RpcError::new(
                "SESSION_NOT_FOUND",
                format!("Session {session_id} was not found"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{RequestFrame, encode_frame};

    fn request(method: &str) -> ClientFrame {
        ClientFrame::Request(RequestFrame {
            id: 1,
            method: method.into(),
            params: RawValue::NULL.to_owned(),
        })
    }

    #[tokio::test]
    async fn thread_changes_writes_and_releases_a_deep_js_reply() {
        use std::fs;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::sync::watch;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let id = Uuid::new_v4();
        let nested = format!(r#"{}"\ud800"{}"#, "[".repeat(8192), "]".repeat(8192));
        let line = format!(
            r#"{{"id":"{id}","sessionId":"{id}","cursor":1e0,"occurredAt":"2026-01-01T00:00:00Z","kind":"output","source":"provider","data":{{"deep":{nested}}}}}"#
        );
        fs::create_dir(root.join("threads")).unwrap();
        fs::write(
            root.join("threads/semantic-transcript.jsonl"),
            format!("{line}\n"),
        )
        .unwrap();
        let mut registry = MethodRegistry::broker(None, || 0);
        crate::methods::sessions::register(
            &mut registry,
            Arc::new(ReadContext {
                state_dir: root.into(),
            }),
        );
        let (mut client, server) = tokio::io::duplex(1024);
        let (tx, _shutdown) = mpsc::channel(1);
        let (_drain, rx) = watch::channel(());
        let task = tokio::spawn(crate::server::connection::serve(
            server,
            Arc::new(registry),
            tx,
            rx,
        ));
        client.write_all(b"{\"type\":\"request\",\"id\":1,\"method\":\"thread.changes\",\"params\":{\"limit\":1.0}}\n").await.unwrap();
        client.shutdown().await.unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        task.await.unwrap().unwrap();
        assert!(reply.contains(&nested));
        let frame = crate::jsjson::document(&reply).unwrap();
        assert_eq!(frame["result"]["nextCursor"], 1);
    }

    #[tokio::test]
    async fn both_method_families_use_one_catalog_and_coordination_replay_per_registry() {
        use crate::jsjson;
        use std::{fs, path::Path};
        let seed = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/store/ts");
        let actor = "00000000-0000-4000-8000-000000000003";
        for agents_first in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let paths = AppPaths {
                app_state_directory: root.into(),
                broker_socket_path: root.join("unused"),
            };
            let catalog = "sessions/catalog.jsonl";
            let journal = "orchestration/worker-coordination-v1.jsonl";
            for name in [catalog, journal, "orchestration/bindings.jsonl"] {
                let file = root.join(name);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::copy(seed.join(name), file).unwrap();
            }
            if !agents_first {
                // Force the spill path with an uncommitted tail.
                fs::OpenOptions::new()
                    .write(true)
                    .open(root.join(journal))
                    .unwrap()
                    .set_len(4 * 1024 * 1024 + 1)
                    .unwrap();
            }
            fs::write(
                root.join("config.json"),
                r#"{"threadRetention":{"maxAgeDays":null}}"#,
            )
            .unwrap();
            let registry = MethodRegistry::for_state(&paths, None).unwrap();
            let (connection, _rx) = Connection::new();
            let call = async |method: &str| {
                let params = json!({"actorSessionId": actor,"view":"all"});
                let frame = ClientFrame::Request(RequestFrame {
                    id: 1,
                    method: method.into(),
                    params: RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
                });
                let reply = registry.dispatch(&connection, frame).await;
                let ServerFrame::Response { outcome, .. } = reply else {
                    panic!("expected response")
                };
                outcome.unwrap()
            };
            // A second open of either synthetic file would now fail.
            fs::write(root.join(catalog), "bad catalog\n").unwrap();
            let agent = "agent.worker.events";
            let activity = "activity.health";
            let (first, second) = if agents_first {
                (agent, activity)
            } else {
                (activity, agent)
            };
            let a = call(first).await;
            fs::write(root.join(journal), "bad journal\n").unwrap();
            let b = call(second).await;
            let (events, health) = if agents_first { (a, b) } else { (b, a) };
            assert_eq!(events["returned"], 5);
            assert_eq!(events["events"][0]["summary"], "Status DECISION_REQUEST");
            assert_eq!(events["state"][0]["truth"]["state"], "interrupted");
            assert!(health["retained"].as_u64().unwrap() > 5);
            assert_eq!(
                call("fleet.workerCoordination")
                    .await
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
            assert_eq!(call(agent).await, events);
            assert_eq!(call(activity).await, health);
            assert!(MethodRegistry::for_state(&paths, None).is_err());
        }
    }

    #[tokio::test]
    async fn subscription_backpressure_and_disconnect_are_observable() {
        let (connection, events) = Connection::new();
        for _ in 0..PUSH_CAPACITY {
            connection.try_push(ServerFrame::FleetInvalidated).unwrap();
        }
        assert!(matches!(
            connection.try_push(ServerFrame::FleetInvalidated),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        drop(events);
        connection.closed().await;
        assert!(matches!(
            connection.try_push(ServerFrame::FleetInvalidated),
            Err(mpsc::error::TrySendError::Closed(_))
        ));
    }

    #[tokio::test]
    async fn rejects_prototype_names_and_unported_methods_with_ts_error_bytes() {
        let registry = MethodRegistry::broker(Some(64), || 0);
        let (context, _rx) = Connection::new();
        for method in [
            "constructor",
            "toString",
            "hasOwnProperty",
            "__proto__",
            "broker.version",
            "broker.handshake",
            "session.attach",
            "fleet.subscribe",
            "local.worker.v1.subscribe",
        ] {
            let reply = registry.dispatch(&context, request(method)).await;
            let expected = format!(
                r#"{{"type":"response","id":1,"ok":false,"error":{{"code":"METHOD_NOT_FOUND","message":"Unknown method {method}"}}}}"#
            );
            assert_eq!(
                encode_frame(&reply).unwrap(),
                format!("{expected}\n").as_bytes()
            );
        }
    }

    #[tokio::test]
    async fn only_missing_orchestrator_omits_result() {
        let mut registry = MethodRegistry::broker(None, || 0);
        let (client, _rx) = Connection::new();
        for (name, suffix) in [("orchestrator.get", ""), ("other", r#","result":null"#)] {
            registry.register(name, |_, _| async { Ok(serde_json::Value::Null) });
            let reply = registry.dispatch(&client, request(name)).await;
            let expected = format!("{{\"type\":\"response\",\"id\":1,\"ok\":true{suffix}}}\n");
            assert_eq!(encode_frame(&reply).unwrap(), expected.as_bytes());
        }
    }

    #[tokio::test]
    async fn broker_queries_ignore_params_and_keep_worker_capacity_shape() {
        let registry = MethodRegistry::broker(None, || 3);
        let (context, _rx) = Connection::new();
        let reply = registry.dispatch(&context, request("broker.status")).await;
        assert_eq!(encode_frame(&reply).unwrap(), format!(
            "{{\"type\":\"response\",\"id\":1,\"ok\":true,\"result\":{{\"healthy\":true,\"pid\":{},\"workers\":{{\"activeWorkers\":3,\"maxConcurrentWorkers\":null}}}}}}\n",
            std::process::id()
        ).as_bytes());
        let reply = registry
            .dispatch(&context, request("broker.shutdown"))
            .await;
        assert_eq!(
            encode_frame(&reply).unwrap(),
            b"{\"type\":\"response\",\"id\":1,\"ok\":true,\"result\":{\"shuttingDown\":true}}\n"
        );
    }
}
