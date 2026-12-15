use super::{Connection, MethodRegistry};
use crate::protocol::{ClientFrame, JsonlDecoder, ServerFrame, encode_frame};
use futures::stream::{FuturesUnordered, StreamExt};
use std::io;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio_util::codec::FramedRead;

const MAX_IN_FLIGHT: usize = 16;

pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    registry: Arc<MethodRegistry>,
    request_shutdown: mpsc::Sender<()>,
    mut drain: watch::Receiver<()>,
) -> io::Result<()> {
    let mut transport = FramedRead::new(stream, JsonlDecoder::default());
    let (context, mut events) = Connection::new();
    let mut in_flight = FuturesUnordered::new();
    let mut reading = true;

    while reading || !in_flight.is_empty() {
        let reply = tokio::select! {
            biased;
            _ = drain.changed(), if reading => {
                reading = false;
                continue;
            }
            Some((response, shutdown)) = in_flight.next(), if !in_flight.is_empty() => {
                if shutdown {
                    // Start the server's 100ms drain even if the requesting peer
                    // has disconnected or refuses to read its acknowledgement.
                    let _ = request_shutdown.try_send(());
                    reading = false;
                }
                response
            }
            Some(event) = events.recv(), if reading => event,
            item = transport.next(), if reading && in_flight.len() < MAX_IN_FLIGHT => {
                match item.transpose()? {
                    Some(Ok(frame)) => {
                        in_flight.push(dispatch(&registry, &context, frame));
                        continue;
                    }
                    Some(Err(error)) => ServerFrame::ProtocolError(error),
                    None => {
                        reading = false;
                        continue;
                    }
                }
            }
        };
        // One writer, with socket backpressure applied before polling more reads.
        transport
            .get_mut()
            .write_all(&encode_frame(&reply)?)
            .await?;
    }
    transport.get_mut().shutdown().await
}

async fn dispatch(
    registry: &MethodRegistry,
    context: &Connection,
    frame: ClientFrame,
) -> (ServerFrame, bool) {
    let shutdown =
        matches!(&frame, ClientFrame::Request(request) if request.method == "broker.shutdown");
    let response = registry.dispatch(context, frame).await;
    let stop = shutdown && matches!(&response, ServerFrame::Response { outcome: Ok(_), .. });
    (response, stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, BufReader, duplex};
    use tokio::sync::{Notify, Semaphore};
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn pipeline_waits_for_capacity_before_admitting_another_request() {
        let mut registry = MethodRegistry::broker(Some(64), || 0);
        let started = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let (signal, gate) = (started.clone(), release.clone());
        registry.register("block", move |_, _| {
            let gate = gate.clone();
            signal.add_permits(1);
            async move {
                gate.acquire().await.unwrap().forget();
                Ok(Value::Null)
            }
        });
        let (mut client, server) = duplex(16 * 1024);
        let (tx, _shutdown) = mpsc::channel(1);
        let (_drain, rx) = watch::channel(());
        let task = tokio::spawn(serve(server, Arc::new(registry), tx, rx));
        timeout(Duration::from_secs(2), async {
            for id in 0..=MAX_IN_FLIGHT {
                let request = json!({"type":"request","id":id,"method":"block","params":null});
                client
                    .write_all(&encode_frame(&request).unwrap())
                    .await
                    .unwrap();
            }
            client.shutdown().await.unwrap();
            started
                .acquire_many(MAX_IN_FLIGHT as u32)
                .await
                .unwrap()
                .forget();
            tokio::task::yield_now().await;
            assert_eq!(started.available_permits(), 0);
            release.add_permits(1);
            started.acquire().await.unwrap().forget();
            release.add_permits(MAX_IN_FLIGHT);
            task.await.unwrap().unwrap();
            let mut replies = BufReader::new(client).lines();
            for _ in 0..=MAX_IN_FLIGHT {
                assert!(replies.next_line().await.unwrap().is_some());
            }
            assert!(replies.next_line().await.unwrap().is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn concurrent_replies_pushes_and_shutdown_share_one_writer() {
        let mut registry = MethodRegistry::broker(Some(64), || 0);
        let release = Arc::new(Notify::new());
        let wait = release.clone();
        registry.register("wait", move |_, params| {
            let wait = wait.clone();
            async move {
                wait.notified().await;
                Ok(params)
            }
        });
        registry.register("subscribe", |connection: Connection, _| async move {
            connection.try_push(ServerFrame::FleetInvalidated).unwrap();
            Ok(json!({"subscribed": true}))
        });
        let (client, server) = duplex(1024);
        let (tx, mut shutdown) = mpsc::channel(1);
        let (_drain, rx) = watch::channel(());
        let task = tokio::spawn(serve(server, Arc::new(registry), tx, rx));
        // A pending request cannot block a subsequent fast one.
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read).lines();
        timeout(Duration::from_secs(2), async {
            write.write_all(concat!(
                "{\"type\":\"request\",\"id\":12,\"method\":\"wait\",\"params\":42}\n",
                "{\"type\":\"request\",\"id\":1,\"method\":\"subscribe\",\"params\":{}}\n"
            ).as_bytes()).await.unwrap();
            let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(reply, json!({"type":"response","id":1,"ok":true,"result":{"subscribed":true}}));
            assert_eq!(lines.next_line().await.unwrap().unwrap(), r#"{"type":"fleet-invalidated"}"#);
            release.notify_one();
            assert_eq!(lines.next_line().await.unwrap().unwrap(), r#"{"type":"response","id":12,"ok":true,"result":42}"#);
            write.write_all(b"{\"type\":\"request\",\"id\":80,\"method\":\"broker.shutdown\",\"params\":{}}\n").await.unwrap();
            assert_eq!(shutdown.recv().await, Some(()));
            assert_eq!(lines.next_line().await.unwrap().unwrap(), r#"{"type":"response","id":80,"ok":true,"result":{"shuttingDown":true}}"#);
            assert!(lines.next_line().await.unwrap().is_none());
            task.await.unwrap().unwrap();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn drain_flushes_dispatched_reply_and_ignores_partial_input() {
        let mut registry = MethodRegistry::broker(Some(64), || 0);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (signal, gate) = (started.clone(), release.clone());
        registry.register("slow", move |_, _| {
            signal.notify_one();
            let gate = gate.clone();
            async move {
                gate.notified().await;
                Ok(json!(1))
            }
        });
        let (mut client, server) = duplex(1024);
        let (tx, _shutdown) = mpsc::channel(1);
        let (drain, rx) = watch::channel(());
        let task = tokio::spawn(serve(server, Arc::new(registry), tx, rx));
        timeout(Duration::from_secs(2), async {
            client
                .write_all(b"{\"type\":\"request\",\"id\":5,\"method\":\"slow\",\"params\":{}}\n{")
                .await
                .unwrap();
            started.notified().await;
            drain.send(()).unwrap();
            release.notify_one();
            let mut lines = BufReader::new(client).lines();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                r#"{"type":"response","id":5,"ok":true,"result":1}"#
            );
            assert!(lines.next_line().await.unwrap().is_none());
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
}
