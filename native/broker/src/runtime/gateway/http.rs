//! The report endpoint serves a single bounded HTTP/1 request per connection.
//! Never forward an arbitrary method or derive operator authority from a grant.
use super::*;
use std::{
    io,
    net::Ipv4Addr,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::{JoinHandle, JoinSet},
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

const HEAD_LIMIT: usize = 16 * 1024;
const REQUEST: Duration = Duration::from_millis(REQUEST_TIMEOUT_MS);
const HEADERS: Duration = Duration::from_millis(HEADERS_TIMEOUT_MS);
pub(super) struct Running {
    stop: CancellationToken,
    owner: JoinHandle<()>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl WorkerGateway {
    /// Called only by the container execution composition. Never exposed as an RPC.
    pub async fn listen(self: &Arc<Self>, events: Arc<dyn ReportChannel>) -> Result<u16> {
        let mut state = self.listener.lock().await;
        if state.is_some() {
            return Err(RegistryError::new(
                "ERR_SERVER_ALREADY_LISTEN",
                "Listen method has been called more than once without closing.",
            ));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let stop = CancellationToken::new();
        let owner = tokio::spawn(accept(listener, Arc::downgrade(self), events, stop.clone()));
        *state = Some(Running { stop, owner });
        Ok(port)
    }
    pub async fn close(&self) {
        let mut state = self.listener.lock().await;
        self.grants.write().clear();
        if let Some(mut running) = state.take() {
            running.stop.cancel();
            let _ = (&mut running.owner).await;
        }
    }
}

async fn accept(
    listener: TcpListener,
    gateway: Weak<WorkerGateway>,
    events: Arc<dyn ReportChannel>,
    stop: CancellationToken,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            connection = listener.accept() => {
                let Ok((stream, _)) = connection else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                if connections.len() >= MAX_CONNECTIONS { continue; }
                let Some(gateway) = gateway.upgrade() else { break };
                let events = events.clone();
                connections.spawn(async move {
                    let _ = serve(stream, &gateway, events.as_ref()).await;
                });
            }
        }
    }
    connections.shutdown().await;
}

type Parsed<T> = std::result::Result<T, Response>;
fn bad() -> Response {
    response(400, "GATEWAY_REQUEST_FAILED")
}
fn timed_out() -> Response {
    response(408, "GATEWAY_REQUEST_FAILED")
}
fn too_large() -> Response {
    response(413, "GATEWAY_BODY_LIMIT")
}

async fn line<R: AsyncRead + Unpin>(reader: &mut BufReader<R>, limit: usize) -> Parsed<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take(limit as u64)
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|_| bad())?;
    if !buf.ends_with(b"\r\n") {
        return Err(bad());
    }
    Ok(buf)
}

async fn head<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Parsed<String> {
    let mut data = Vec::new();
    loop {
        let part = line(reader, HEAD_LIMIT - data.len()).await?;
        if part.len() == 2 {
            break;
        }
        data.extend_from_slice(&part);
    }
    String::from_utf8(data).map_err(|_| bad())
}

enum Framing {
    Fixed(usize),
    Chunked,
}

fn request(head: &str) -> Parsed<(Request<'_>, Framing, bool)> {
    let mut rows = head.split_terminator("\r\n");
    let mut fields = rows.next().ok_or_else(bad)?.split(' ');
    let method = fields.next().ok_or_else(bad)?;
    let url = fields.next().ok_or_else(bad)?;
    let version = fields.next().ok_or_else(bad)?;
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") || fields.next().is_some() {
        return Err(bad());
    }
    let mut headers = IndexMap::new();
    for row in rows {
        let (name, value) = row.split_once(':').ok_or_else(bad)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_|~".contains(&c))
            || value.bytes().any(|c| c != b'\t' && c.is_ascii_control())
        {
            return Err(bad());
        }
        let name = name.to_ascii_lowercase();
        let value = value.trim_matches([' ', '\t']);
        if matches!(
            name.as_str(),
            "host"
                | "authorization"
                | "origin"
                | "content-type"
                | "content-length"
                | "transfer-encoding"
                | "expect"
        ) && headers.insert(name, value).is_some()
        {
            return Err(bad());
        }
    }
    let get = |key: &str| headers.get(key).copied();
    if version == "HTTP/1.1" && get("host").is_none_or(str::is_empty) {
        return Err(bad());
    }
    let frame = match (get("content-length"), get("transfer-encoding")) {
        (None, None) => Framing::Fixed(0),
        (Some(n), None) if n.bytes().all(|c| c.is_ascii_digit()) => {
            Framing::Fixed(n.parse().map_err(|_| bad())?)
        }
        (None, Some(encoding)) if encoding.eq_ignore_ascii_case("chunked") => Framing::Chunked,
        _ => return Err(bad()),
    };
    let request = Request {
        method,
        url,
        origin: get("origin"),
        content_type: get("content-type"),
        authorization: get("authorization"),
        body: &[],
    };
    Ok((
        request,
        frame,
        get("expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")),
    ))
}

async fn body<R: AsyncRead + Unpin>(reader: &mut BufReader<R>, frame: Framing) -> Parsed<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let size = match frame {
            Framing::Fixed(n) => n,
            Framing::Chunked => {
                let raw = line(reader, HEAD_LIMIT).await?;
                let digits = raw[..raw.len() - 2]
                    .split(|&c| c == b';')
                    .next()
                    .ok_or_else(bad)?;
                if !digits.iter().all(u8::is_ascii_hexdigit) {
                    return Err(bad());
                }
                let text = std::str::from_utf8(digits).map_err(|_| bad())?;
                let n = usize::from_str_radix(text, 16).map_err(|_| bad())?;
                if n == 0 {
                    // Ignore trailers. They cannot change grant, framing or routing.
                    head(reader).await?;
                    return Ok(bytes);
                }
                n
            }
        };
        let start = bytes.len();
        if size > BODY_LIMIT - start {
            return Err(too_large());
        }
        bytes.resize(start + size, 0);
        reader
            .read_exact(&mut bytes[start..])
            .await
            .map_err(|_| bad())?;
        if matches!(frame, Framing::Fixed(_)) {
            return Ok(bytes);
        }
        let mut crlf = [0; 2];
        reader.read_exact(&mut crlf).await.map_err(|_| bad())?;
        if crlf != *b"\r\n" {
            return Err(bad());
        }
    }
}
async fn route<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    gateway: &WorkerGateway,
    events: &dyn ReportChannel,
) -> Parsed<Response> {
    let end = Instant::now() + REQUEST;
    let mut reader = BufReader::new(stream);
    let headers = timeout(HEADERS, head(&mut reader))
        .await
        .map_err(|_| timed_out())??;
    let (request, frame, expect) = request(&headers)?;
    let permit = gateway.authorize(&request, events)?;
    let bytes = timeout_at(end, async {
        if expect {
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .map_err(|_| bad())?;
        }
        body(&mut reader, frame).await
    })
    .await
    .map_err(|_| timed_out())??;
    Ok(gateway.dispatch(permit, &bytes, events).await)
}
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    gateway: &WorkerGateway,
    events: &dyn ReportChannel,
) -> io::Result<()> {
    let (status, result) = route(&mut stream, gateway, events)
        .await
        .unwrap_or_else(|reply| reply);
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Bad Request",
    };
    let payload = jsjson::to_vec(&result).map_err(io::Error::other)?;
    let headers = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    timeout(REQUEST, async {
        stream.write_all(headers.as_bytes()).await?;
        stream.write_all(&payload).await?;
        stream.shutdown().await
    })
    .await?
}
#[cfg(test)]
mod tests;
