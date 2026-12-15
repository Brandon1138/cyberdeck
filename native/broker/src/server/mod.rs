//! One admission loop and a bounded task per Unix client.
mod connection;
mod router;
mod socket;

use crate::BrokerError;
pub use router::{Connection, Method, MethodRegistry};
use socket::SocketPath;
use std::io;
use std::path::Path;
use std::sync::Arc;
use tokio::net::UnixListener;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Duration, timeout};

pub const MAX_CONNECTIONS: usize = 256;
const DRAIN_LIMIT: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    Request,
    Sigterm,
    Sigint,
}

impl ShutdownReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Sigterm => "SIGTERM",
            Self::Sigint => "SIGINT",
        }
    }
}

pub struct BrokerServer {
    listener: UnixListener,
    socket: SocketPath,
    registry: Arc<MethodRegistry>,
    clients: JoinSet<()>,
    shutdown: mpsc::Sender<()>,
    requests: mpsc::Receiver<()>,
    drain: watch::Sender<()>,
}

impl BrokerServer {
    pub async fn bind(socket_path: &Path, registry: MethodRegistry) -> Result<Self, BrokerError> {
        let (listener, socket) = SocketPath::bind(socket_path).await?;
        let (shutdown, requests) = mpsc::channel(1);
        Ok(Self {
            listener,
            socket,
            registry: Arc::new(registry),
            clients: JoinSet::new(),
            shutdown,
            requests,
            drain: watch::channel(()).0,
        })
    }

    pub async fn serve_until(
        &mut self,
        stop: impl Future<Output = ShutdownReason>,
    ) -> io::Result<ShutdownReason> {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                reason = &mut stop => return Ok(reason),
                Some(()) = self.requests.recv() => return Ok(ShutdownReason::Request),
                _ = self.clients.join_next(), if !self.clients.is_empty() => {}
                result = self.listener.accept() => {
                    let (stream, _) = match result {
                        Ok(peer) => peer,
                        Err(error) if matches!(error.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted) => continue,
                        // The OS file limit may be below MAX_CONNECTIONS. Keep
                        // existing clients alive while waiting for a free fd.
                        Err(error) if matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    if self.clients.len() >= MAX_CONNECTIONS {
                        // Reject excess peers without allocating a decoder or task.
                        continue;
                    }
                    let registry = self.registry.clone();
                    let shutdown = self.shutdown.clone();
                    let drain = self.drain.subscribe();
                    self.clients.spawn(async move {
                        // A reset or broken pipe is confined to this peer.
                        let _ = connection::serve(stream, registry, shutdown, drain).await;
                    });
                }
            }
        }
    }

    pub async fn close(mut self) -> io::Result<()> {
        drop(self.listener);
        let _ = self.drain.send(());
        let clients = &mut self.clients;
        if timeout(DRAIN_LIMIT, async {
            while clients.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            clients.shutdown().await;
        }
        self.socket.unlink()
    }
}
