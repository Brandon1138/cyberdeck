//! Writable workers wait for verified default-drop evidence. The loopback
//! CONNECT proxy resolves an exact allowlist once and pins a public IPv4.
use super::*;
use std::net::{Ipv4Addr, SocketAddr};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{Instant, timeout},
};

const HOSTS: [&str; 4] = [
    "api.anthropic.com",
    "chatgpt.com",
    "api.openai.com",
    "auth.openai.com",
];
pub fn permitted_connect_target(authority: &str) -> Option<&str> {
    authority.strip_suffix(":443").filter(|h| HOSTS.contains(h))
}
pub fn public_worker_address(address: &str) -> bool {
    let Ok(ip) = address.parse::<Ipv4Addr>() else {
        return false;
    };
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 168 | 0, ..]
            | [192, 88, 99, _]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}
pub fn resolve_worker_destination(host: &str, addresses: &[String]) -> Result<Ipv4Addr> {
    if !HOSTS.contains(&host) {
        return Err(err("WORKER_EGRESS_DESTINATION_REFUSED"));
    }
    if addresses.iter().any(|a| !public_worker_address(a)) {
        return Err(err("WORKER_EGRESS_ADDRESS_REFUSED"));
    }
    addresses
        .first()
        .and_then(|a| a.parse().ok())
        .ok_or_else(|| err("WORKER_EGRESS_ADDRESS_REFUSED"))
}
fn target(header: &[u8]) -> Option<&str> {
    let s = std::str::from_utf8(header).ok()?.strip_suffix("\r\n\r\n")?;
    let mut lines = s.split("\r\n");
    let mut words = lines.next()?.split(' ');
    if words.next()? != "CONNECT" {
        return None;
    }
    let host = permitted_connect_target(words.next()?)?;
    if !matches!(words.next()?, "HTTP/1.1" | "HTTP/1.0") || words.next().is_some() {
        return None;
    }
    for line in lines {
        let (key, _) = line.split_once(':')?;
        if key.is_empty()
            || key.trim() != key
            || key.eq_ignore_ascii_case("origin")
            || line.contains(['\r', '\n', '\0'])
        {
            return None;
        }
    }
    Some(host)
}
async fn destination(socket: &mut TcpStream) -> Option<Ipv4Addr> {
    let mut header = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let n = socket.read(&mut buf).await.ok()?;
        if n == 0 || header.len() + n > 16384 {
            return None;
        }
        header.extend_from_slice(&buf[..n]);
        if header.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let host = target(&header)?;
    let addresses: Vec<_> = tokio::net::lookup_host((host, 443))
        .await
        .ok()?
        .filter(SocketAddr::is_ipv4)
        .map(|a| a.ip().to_string())
        .collect();
    resolve_worker_destination(host, &addresses).ok()
}
async fn relay(mut socket: TcpStream) -> std::io::Result<()> {
    let deadline = Duration::from_secs(5);
    let Ok(Some(ip)) = timeout(deadline, destination(&mut socket)).await else {
        return socket
            .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
            .await;
    };
    let mut remote = timeout(deadline, TcpStream::connect((ip, 443))).await??;
    socket
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    let idle = Duration::from_secs(120);
    let mut a = [0; 8192];
    let mut b = [0; 8192];
    loop {
        tokio::select! {
            n=socket.read(&mut a)=>{let n=n?;if n==0{break}timeout(idle,remote.write_all(&a[..n])).await??;}
            n=remote.read(&mut b)=>{let n=n?;if n==0{break}timeout(idle,socket.write_all(&b[..n])).await??;}
            _=tokio::time::sleep(idle)=>break
        }
    }
    Ok(())
}
pub struct WorkerEgressProxy {
    pub port: u16,
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}
impl WorkerEgressProxy {
    pub async fn listen() -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let cancel = CancellationToken::new();
        let closing = cancel.clone();
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {biased;
                    _=closing.cancelled()=>break,
                    _=clients.join_next(),if !clients.is_empty()=>(),
                    incoming=listener.accept()=>match incoming{
                        Ok((socket,_)) if clients.len()<64=>{clients.spawn(relay(socket));}
                        Ok(_)=>(),
                        Err(_)=>tokio::time::sleep(Duration::from_millis(100)).await,
                    }
                }
            }
            clients.shutdown().await;
        });
        Ok(Self {
            port,
            cancel,
            task: Some(task),
        })
    }
    pub async fn close(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}
impl Drop for WorkerEgressProxy {
    fn drop(&mut self) {
        self.cancel.cancel()
    }
}
pub async fn prepare_worker_network(
    client: &OrbStackClient,
    image: &str,
    ctx: &Value,
    proxy: u16,
) -> Result<String> {
    if proxy == 0 {
        return Err(err("WORKER_EGRESS_PROXY_REQUIRED"));
    }
    let label = client
        .command(&[
            "image",
            "inspect",
            image,
            "--format",
            r#"{{index .Config.Labels "cyberdeck.network-boundary"}}"#,
        ])
        .await?;
    if label.trim() != "1" {
        return Err(err("WORKER_NETWORK_IMAGE_REQUIRED"));
    }
    let host=client.command(&["run","--rm","--user","1000:1000","--cap-drop","ALL","--security-opt","no-new-privileges","--read-only","--network","bridge","--entrypoint","node",image,"-e",
        r#"require("dns").lookup("host.docker.internal",{family:4},(e,a)=>{if(e)process.exit(1);console.log(a)})"#]).await?.trim().to_owned();
    if host.parse::<Ipv4Addr>().is_err() {
        return Err(err("WORKER_NETWORK_HOST_UNRESOLVED"));
    }
    let creds = PathBuf::from(text(&ctx["hostCredentials"]));
    let policy = json!({"version":1,"nonce":Uuid::new_v4(),"hostAddress":host,"proxyPort":proxy,"reportPort":contexts::reporting_port(ctx)?});
    blocking(move || {
        files::optional(std::fs::remove_file(creds.join("network-ready")))?;
        atomic(&creds.join("network-policy.json"), encode(&policy)?)
    })
    .await?;
    Ok(host)
}
pub async fn activate_worker_network(
    client: &OrbStackClient,
    image: &str,
    r: &Value,
    ctx: &Value,
) -> Result<()> {
    let creds = PathBuf::from(text(&ctx["hostCredentials"]));
    let file = creds.join("network-policy.json");
    let policy = blocking(move || read(&file)).await?;
    let helper = format!("{}-firewall", container_name(r)?);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !client
        .inspect(r)
        .await?
        .is_some_and(|v| v["State"]["Running"] == true)
    {
        if Instant::now() >= deadline {
            return Err(err("WORKER_NETWORK_START_TIMEOUT"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let output = client
        .command(&[
            "run",
            "--rm",
            "--name",
            &helper,
            "--label",
            &format!("cyberdeck.network-helper={}", text(&r["executionId"])),
            "--network",
            &format!("container:{}", text(&r["backendId"])),
            "--user",
            "0:0",
            "--cap-drop",
            "ALL",
            "--cap-add",
            "NET_ADMIN",
            "--security-opt",
            "no-new-privileges",
            "--read-only",
            "--pids-limit",
            "32",
            "--memory",
            "134217728",
            "--cpus",
            "0.25",
            "--tmpfs",
            "/run:rw,nosuid,nodev,size=1048576",
            "--entrypoint",
            "node",
            image,
            "/opt/cyberdeck/firewall.mjs",
            &policy["reportPort"].to_string(),
            &policy["proxyPort"].to_string(),
            text(&policy["hostAddress"]),
        ])
        .await?;
    let evidence = parse(&output)?;
    if evidence["version"] != 1
        || evidence["ipv4"] != "default-drop"
        || evidence["ipv6"] != "default-drop"
    {
        return Err(err("WORKER_NETWORK_UNVERIFIED"));
    }
    blocking(move || {
        atomic(&creds.join("network-evidence.json"), encode(&evidence)?)?;
        atomic(&creds.join("network-ready"), uuid(text(&policy["nonce"]))?)
    })
    .await
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_connect_only() {
        let ok = b"CONNECT chatgpt.com:443 HTTP/1.1\r\nHost: chatgpt.com\r\n\r\n";
        assert_eq!(target(ok), Some("chatgpt.com"));
        assert!(target(&[ok.as_slice(), b"more"].concat()).is_none());
        assert!(target(b"CONNECT chatgpt.com:443 HTTP/1.1\r\noRiGiN: test\r\n\r\n").is_none());
        assert!(
            resolve_worker_destination("chatgpt.com", &["1.2.3.4".into(), "127.0.0.1".into()])
                .is_err()
        );
    }
}
