use super::{Connection, MethodRegistry};
use crate::protocol::{ClientFrame, JsonlDecoder, RpcError, ServerFrame, encode_frame};
use bytes::BytesMut;
use futures::stream::{FuturesUnordered, StreamExt};
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc, watch};
use tokio::time::timeout;

const MAX_IN_FLIGHT: usize = 16;
const READ_SIZE: usize = 64 * 1024;

// Only the first line completed in a read can exceed READ_SIZE. Limit the
// *additional* large raw copies across connections and keep expensive parsing
// off the reactor. A line larger than the budget runs alone, never rejected.
const DECODE_KIB: usize = 64 * 1024;
static DECODE_BYTES: Semaphore = Semaphore::const_new(DECODE_KIB);
static DECODERS: Semaphore = Semaphore::const_new(2);

async fn parse_large(
    line: BytesMut,
) -> io::Result<(Result<ClientFrame, RpcError>, SemaphorePermit<'static>)> {
    let kib = line.len().div_ceil(1024).min(DECODE_KIB);
    let bytes = DECODE_BYTES
        .acquire_many(kib as u32)
        .await
        .map_err(io::Error::other)?;
    let worker = DECODERS.acquire().await.map_err(io::Error::other)?;
    tokio::task::spawn_blocking(move || {
        let _worker = worker;
        (JsonlDecoder::parse(&line), bytes)
    })
    .await
    .map_err(io::Error::other)
}

// Keep the scratch buffer on the polling stack, not in every idle client's
// future. A read corresponds to one Node "data" callback.
async fn read_chunk<S: AsyncRead + Unpin>(
    stream: &mut S,
    pending: &mut BytesMut,
) -> io::Result<usize> {
    std::future::poll_fn(|cx| {
        let mut scratch = [std::mem::MaybeUninit::uninit(); READ_SIZE];
        let mut chunk = ReadBuf::uninit(&mut scratch);
        std::task::ready!(Pin::new(&mut *stream).poll_read(cx, &mut chunk))?;
        pending.extend_from_slice(chunk.filled());
        std::task::Poll::Ready(Ok(chunk.filled().len()))
    })
    .await
}

async fn write<S: AsyncWrite + Unpin>(stream: &mut S, frame: ServerFrame) -> io::Result<()> {
    // Thread replies can contain arbitrarily nested event.data. Release the
    // tree iteratively before the first await, even on an encoding error.
    let bytes = encode_frame(&frame);
    if let ServerFrame::Response {
        outcome: Ok(value), ..
    } = frame
    {
        crate::jsjson::discard(value);
    }
    stream.write_all(&bytes?).await
}

#[cfg(test)]
pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    registry: Arc<MethodRegistry>,
    request_shutdown: mpsc::Sender<()>,
    drain: watch::Receiver<()>,
) -> io::Result<()> {
    serve_peer(stream, registry, request_shutdown, drain, None).await
}

pub(super) async fn serve_peer<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    registry: Arc<MethodRegistry>,
    request_shutdown: mpsc::Sender<()>,
    mut drain: watch::Receiver<()>,
    peer: Option<u32>,
) -> io::Result<()> {
    let mut pending = BytesMut::new();
    let mut decoder = JsonlDecoder::default();
    let (mut context, mut events) = Connection::new();
    context.operator_peer = peer;
    let mut in_flight = FuturesUnordered::new();
    let mut reading = true;
    // At most one read's complete frames await admission. The first large
    // request holds its byte reservation until passed to the method.
    let mut batch = VecDeque::new();
    let mut shutdown = None;

    while reading || !in_flight.is_empty() || !batch.is_empty() {
        while in_flight.len() < MAX_IN_FLIGHT
            && let Some((frame, budget)) = batch.pop_front()
        {
            in_flight.push(dispatch(&registry, &context, frame, budget));
        }
        let (reply, stop) = tokio::select! {
            biased;
            _ = drain.changed(), if reading => {
                reading = false;
                continue;
            }
            Some(result) = in_flight.next(), if !in_flight.is_empty() => result,
            // setImmediate in TS runs after the ready promise continuations
            // from this batch. Slow methods then have the normal server drain.
            _ = std::future::ready(()), if shutdown.is_some() && batch.is_empty() => {
                drop(shutdown.take());
                continue;
            }
            Some(event) = events.recv(), if reading => (event, false),
            size = read_chunk(&mut stream, &mut pending), if reading && in_flight.len() < MAX_IN_FLIGHT => {
                if size? == 0 {
                    reading = false;
                    continue;
                }
                // Direct protocol errors precede rejected route promises, which
                // in turn precede the results of async broker methods.
                let mut rejected = Vec::new();
                while let Some(line) = decoder.next_line(&mut pending) {
                    let (frame, budget) = if line.len() > READ_SIZE {
                        let (frame, bytes) = parse_large(line).await?;
                        (frame, Some(bytes))
                    } else {
                        (JsonlDecoder::parse(&line), None)
                    };
                    match frame {
                        Err(error) => write(&mut stream, ServerFrame::ProtocolError(error)).await?,
                        Ok(ClientFrame::Request(request)) if !registry.contains(&request.method) => {
                            rejected.push(registry.dispatch(&context, ClientFrame::Request(request)).await);
                        }
                        Ok(frame @ ClientFrame::Request(_)) => batch.push_back((frame, budget)),
                        Ok(frame) => {
                            if let Some(reply) = registry.control(&context, frame).await {
                                write(&mut stream, reply).await?
                            }
                        }
                    }
                }
                for error in rejected {
                    write(&mut stream, error).await?;
                }
                continue;
            }
        };
        if stop {
            reading = false;
            shutdown.get_or_insert_with(|| Shutdown(&request_shutdown));
        }
        if shutdown.is_some() {
            timeout(super::DRAIN_LIMIT, write(&mut stream, reply)).await??;
        } else {
            write(&mut stream, reply).await?;
        }
    }
    drop(shutdown);
    stream.shutdown().await
}

// A broken pipe or stalled writer must not swallow a successful shutdown.
struct Shutdown<'a>(&'a mpsc::Sender<()>);

impl Drop for Shutdown<'_> {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
    }
}

// Reserve in the synchronous admission loop, before FuturesUnordered can
// poll requests out of order. Only the job plane shares this sequencing.
fn dispatch(
    registry: &Arc<MethodRegistry>,
    context: &Connection,
    frame: ClientFrame,
    budget: Option<SemaphorePermit<'static>>,
) -> impl Future<Output = (ServerFrame, bool)> {
    let shutdown =
        matches!(&frame, ClientFrame::Request(request) if request.method == "broker.shutdown");
    if let ClientFrame::Request(request) = &frame
        && (request.method.starts_with("job.") || request.method.starts_with("control."))
    {
        let id = request.id;
        let (done, next) = tokio::sync::oneshot::channel();
        let previous = registry.job_order.lock().replace(next);
        let registry = registry.clone();
        let context = context.clone();
        // A dropped reply must not release the next operation while this
        // one's blocking task is still running. Wait outside the worker pool.
        let task = tokio::spawn(super::writers::track(async move {
            let _budget = budget;
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            crate::methods::control::JOB_ORDER
                .scope(
                    std::cell::Cell::new(Some(done)),
                    registry.dispatch(&context, frame),
                )
                .await
        }));
        return futures::future::Either::Left(async move {
            let response = task.await.unwrap_or_else(|e| ServerFrame::Response {
                id,
                outcome: Err(RpcError::new("INTERNAL_ERROR", e.to_string())),
            });
            (response, false)
        });
    }
    futures::future::Either::Right(async move {
        let _budget = budget;
        let response = registry.dispatch(context, frame).await;
        let stop = shutdown && matches!(&response, ServerFrame::Response { outcome: Ok(_), .. });
        (response, stop)
    })
}

#[cfg(test)]
impl MethodRegistry {
    pub(crate) async fn dispatch_ordered(
        self: &Arc<Self>,
        context: &Connection,
        frame: ClientFrame,
    ) -> ServerFrame {
        dispatch(self, context, frame, None).await.0
    }
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/p2_jobs/dispatch.rs"]
mod jobs_tests;
