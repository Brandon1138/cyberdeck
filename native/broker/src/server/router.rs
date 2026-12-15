use crate::BrokerError;
use crate::paths::AppPaths;
use crate::protocol::{ClientFrame, MethodResult, RpcError, ServerFrame};
use futures::future::BoxFuture;
use serde_json::{json, value::RawValue};
use std::collections::HashMap;
use std::future::Future;
use tokio::sync::mpsc;
use uuid::Uuid;

const PUSH_CAPACITY: usize = 16;

/// A method can keep this handle for a subscription. Pushes share the connection's
/// single writer with RPC replies. A slow reader must not grow a queue indefinitely.
#[derive(Clone)]
pub struct Connection {
    pub id: Uuid,
    events: mpsc::Sender<ServerFrame>,
}

impl Connection {
    pub(super) fn new() -> (Self, mpsc::Receiver<ServerFrame>) {
        let (events, rx) = mpsc::channel(PUSH_CAPACITY);
        (
            Self {
                id: Uuid::new_v4(),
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

pub struct MethodRegistry {
    methods: HashMap<&'static str, Box<dyn Method>>,
}

impl MethodRegistry {
    /// R3 registration point, called under the broker lock before listen.
    /// Load the catalog from paths.app_state_directory, pass its active worker
    /// count to broker(), then register the store-backed handlers here.
    pub(crate) fn for_state(_paths: &AppPaths, ceiling: Option<u64>) -> Result<Self, BrokerError> {
        let mut registry = crate::methods::sessions::for_state(_paths, ceiling)?;
        let ctx = std::sync::Arc::new(crate::projection::context::ReadContext {
            state_dir: _paths.app_state_directory.clone(),
        });
        crate::methods::agents::register(&mut registry, ctx);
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

    pub(super) fn contains(&self, name: &str) -> bool {
        self.methods.contains_key(name)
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

    #[tokio::test]
    async fn no_control_input_before_attach() {
        let registry = MethodRegistry::broker(Some(64), || 0);
        let (context, _rx) = Connection::new();
        let id = Uuid::new_v4().to_string();
        for frame in [
            ClientFrame::Input {
                session_id: id.clone(),
                data: "QQ==".into(),
            },
            ClientFrame::Resize {
                session_id: id.clone(),
                cols: 80,
                rows: 24,
            },
        ] {
            assert_eq!(
                registry.dispatch(&context, frame).await,
                ServerFrame::ProtocolError(RpcError::invalid_frame("Watch clients are read-only"))
            );
        }
        let detach = ClientFrame::Detach {
            session_id: id.clone(),
        };
        assert_eq!(
            registry.dispatch(&context, detach).await,
            ServerFrame::ProtocolError(RpcError::new(
                "SESSION_NOT_FOUND",
                format!("Session {id} was not found")
            ))
        );
    }
}
