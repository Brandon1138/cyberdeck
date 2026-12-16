use super::super::{CyberdeckMcpLaunch, blocking, source_environment};
use super::{
    ProviderError, Result,
    effective_instructions::{ReaderCommand, read_codex_developer_instructions},
    native_session_identity::codex_developer_instructions,
    remote_bootstrap::CodexRemoteBootstrap,
    remote_thread_readiness::{Socket, connect},
};
use crate::{jsjson, store::files};
use futures::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use serde_json::{Value, json};
use std::{
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{UnixListener, UnixStream},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, accept_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default)]
pub struct BridgeOptions {
    pub session_id: String,
    pub home_directory: PathBuf,
    pub mcp: Option<CyberdeckMcpLaunch>,
    pub developer_instructions: Option<String>,
    pub socket_root: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub reader: ReaderCommand,
}

fn thread(frame: &Value) -> bool {
    matches!(
        frame["method"].as_str(),
        Some("thread/start" | "thread/resume" | "thread/fork")
    )
}
fn instructions<'a>(params: &'a Value, o: &'a BridgeOptions) -> Option<&'a str> {
    o.developer_instructions
        .as_deref()
        .or_else(|| params["developerInstructions"].as_str())
        .or_else(|| params["config"]["developer_instructions"].as_str())
}
fn object(value: &mut Value) {
    if value.is_object() {
        return;
    }
    let mut fields = json!({});
    match value.take() {
        Value::Array(values) => {
            for (i, v) in values.into_iter().enumerate() {
                fields[i.to_string()] = v;
            }
        }
        Value::String(s) => {
            for (i, u) in jsjson::utf16_units(&s).enumerate() {
                fields[i.to_string()] = jsjson::from_utf16([u]).into();
            }
        }
        _ => (),
    }
    *value = fields;
}
fn bind(frame: &mut Value, o: &BridgeOptions, inherited: Option<&str>) -> Result<String> {
    let p = &mut frame["params"];
    let text = codex_developer_instructions(&o.session_id, instructions(p, o).or(inherited));
    object(p);
    if let Some(old) = p.get_mut("developerInstructions") {
        jsjson::discard(old.take());
    }
    p["developerInstructions"] = text.into();
    object(&mut p["config"]);
    if let Some(old) = p["config"].get_mut("features.hooks") {
        jsjson::discard(old.take());
    }
    p["config"]["features.hooks"] = false.into();
    if let Some(mcp) = &o.mcp {
        if let Some(old) = p["config"].get_mut("mcp_servers.cyberdeck") {
            jsjson::discard(old.take());
        }
        p["config"]["mcp_servers.cyberdeck"] = mcp.server(&o.session_id);
    }
    Ok(jsjson::stringify(frame)?)
}

pub fn bind_codex_thread_mcp(
    data: &str,
    o: &BridgeOptions,
    inherited: Option<&str>,
) -> Result<String> {
    let mut frame = jsjson::document(data)?;
    if frame.is_null() {
        return Err(ProviderError::new(
            "Cannot read properties of null (reading 'method')",
        ));
    }
    if !thread(&frame) {
        return Ok(data.into());
    }
    bind(&mut frame, o, inherited)
}

async fn prepare(frame: &mut Value, o: &BridgeOptions) -> Result<String> {
    let p = &frame["params"];
    let mut inherited = None;
    if instructions(p, o).is_none() {
        let cwd = match p["cwd"]
            .as_str()
            .map(PathBuf::from)
            .or_else(|| o.cwd.clone())
        {
            Some(cwd) => cwd,
            None => std::env::current_dir()?,
        };
        let mut env = source_environment();
        env.insert(
            "CODEX_HOME".into(),
            o.home_directory.to_string_lossy().into_owned(),
        );
        inherited = read_codex_developer_instructions(&cwd, &env, &o.reader).await?;
    }
    bind(frame, o, inherited.as_deref())
}
pub async fn prepare_codex_thread_mcp(data: &str, o: &BridgeOptions) -> Result<String> {
    let mut frame = jsjson::document(data)?;
    if frame.is_null() {
        return Err(ProviderError::new(
            "Cannot read properties of null (reading 'method')",
        ));
    }
    if !thread(&frame) {
        return Ok(data.into());
    }
    prepare(&mut frame, o).await
}

pub struct CodexRemoteMcpBridge {
    pub address: String,
    cancel: CancellationToken,
    server: Option<JoinHandle<Result<()>>>,
}
impl CodexRemoteMcpBridge {
    pub async fn close(&mut self) -> Result<()> {
        self.cancel.cancel();
        if let Some(server) = self.server.take() {
            server.await??;
        }
        Ok(())
    }
}
impl Drop for CodexRemoteMcpBridge {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

const HANDSHAKE: Duration = Duration::from_secs(5);
fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(16 * 1024)
        .write_buffer_size(0)
        .max_message_size(Some(64 << 20))
        .max_frame_size(Some(64 << 20))
        .max_write_buffer_size(65 << 20)
}
fn upstream(o: &BridgeOptions) -> PathBuf {
    o.home_directory
        .join("app-server-control/app-server-control.sock")
}
async fn daemon(o: &BridgeOptions) -> Result<Socket> {
    timeout(HANDSHAKE, connect(&upstream(o), limits()))
        .await
        .map_err(|_| ProviderError::new("Opening handshake has timed out"))?
}
fn private_dir(root: &Path) -> Result<PathBuf> {
    files::ensure_private_directory(root)?;
    for _ in 0..16 {
        let path = root.join(format!(
            "orc-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(ProviderError::new(
        "Cannot allocate private Codex bridge directory",
    ))
}

pub async fn open_codex_remote_mcp_bridge(options: BridgeOptions) -> Result<CodexRemoteMcpBridge> {
    // Probe before exposing any endpoint or launching a TUI.
    drop(daemon(&options).await?);
    let root = options.socket_root.clone().unwrap_or_else(|| {
        PathBuf::from(format!("/tmp/cyberdeck-codex-{}", nix::unistd::getuid()))
    });
    let dir = blocking(move || private_dir(&root)).await?;
    let path = dir.join("remote.sock");
    let bootstrap = Arc::new(CodexRemoteBootstrap::new(
        options.home_directory.clone(),
        options.session_id.clone(),
    ));
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) => {
            let _ = bootstrap.revoke().await;
            tokio::fs::remove_dir_all(dir).await?;
            return Err(e.into());
        }
    };
    let options = Arc::new(options);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let server = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        let result = loop {
            tokio::select! {
                biased;
                _=stop.cancelled()=>break Ok(()),
                Some(_)=connections.join_next(),if !connections.is_empty()=>(),
                stream=listener.accept(),if connections.len()<32=>{
                    let (stream,_)=match stream{Ok(pair)=>pair,Err(e)=>break Err(e)};
                    let bootstrap=bootstrap.clone();
                    let options=options.clone();
                    connections.spawn(async move {
                        let _=relay(stream,&options,&bootstrap).await;
                        let _=bootstrap.revoke().await;
                    });
                }
            }
        };
        let revoke = bootstrap.revoke().await;
        connections.shutdown().await;
        drop(listener);
        tokio::fs::remove_dir_all(dir).await?;
        revoke?;
        Ok(result?)
    });
    Ok(CodexRemoteMcpBridge {
        address: format!("unix://{}", path.display()),
        server: Some(server),
        cancel,
    })
}

async fn relay(
    stream: UnixStream,
    o: &BridgeOptions,
    bootstrap: &CodexRemoteBootstrap,
) -> Result<()> {
    let client = timeout(HANDSHAKE, accept_async_with_config(stream, Some(limits())))
        .await
        .map_err(|_| ProviderError::new("Opening handshake has timed out"))??;
    forward_pair(client, daemon(o).await?, o, bootstrap).await
}

async fn forward_pair<T: AsyncRead + AsyncWrite + Unpin>(
    client: WebSocketStream<T>,
    upstream: WebSocketStream<T>,
    o: &BridgeOptions,
    bootstrap: &CodexRemoteBootstrap,
) -> Result<()> {
    let (to_daemon, from_daemon) = upstream.split();
    let (to_client, from_client) = client.split();
    tokio::select! {
        result=forward(from_client,to_daemon,Some(o),bootstrap)=>result,
        result=forward(from_daemon,to_client,None,bootstrap)=>result,
    }
}

// One outstanding write in each direction. Backpressure never becomes an
// unbounded queue and native notifications can revoke during config resolution.
async fn forward<T: AsyncRead + AsyncWrite + Unpin>(
    mut src: SplitStream<WebSocketStream<T>>,
    mut dest: SplitSink<WebSocketStream<T>, Message>,
    outgoing: Option<&BridgeOptions>,
    bootstrap: &CodexRemoteBootstrap,
) -> Result<()> {
    while let Some(message) = src.next().await {
        let mut message = message?;
        match &message {
            Message::Close(_) => break,
            Message::Binary(_) => bootstrap.revoke().await?,
            Message::Text(data) => {
                if let Some(o) = outgoing {
                    let mut frame = jsjson::document(data)?;
                    if thread(&frame) {
                        message = Message::text(prepare(&mut frame, o).await?);
                    }
                    bootstrap.outgoing_frame(&frame).await?;
                } else {
                    bootstrap.incoming(data).await?;
                }
            }
            _ => continue, // tungstenite handles ping/pong on its own connection.
        }
        dest.send(message).await?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::super::remote_bootstrap::read_bootstrap;
    use super::*;
    use tokio::io::duplex;
    use tokio_tungstenite::tungstenite::protocol::Role;
    #[tokio::test]
    async fn relay_over_memory_pipes_orders_receipt_before_reply_and_revocation_before_input() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let bootstrap = CodexRemoteBootstrap::new(home.into(), "actor".into());
        let opts = BridgeOptions {
            session_id: "actor".into(),
            home_directory: home.into(),
            developer_instructions: Some("keep".into()),
            mcp: Some(CyberdeckMcpLaunch {
                node_path: "/node".into(),
                cli_path: "/cli.js".into(),
            }),
            reader: ReaderCommand {
                executable: "/bin/false".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let (a, b) = duplex(128);
        let (c, d) = duplex(128);
        let ws = |pipe, role| WebSocketStream::from_raw_socket(pipe, role, Some(limits()));
        let mut tui = ws(a, Role::Client).await;
        let mut daemon = ws(d, Role::Server).await;
        let pair = forward_pair(
            ws(b, Role::Server).await,
            ws(c, Role::Client).await,
            &opts,
            &bootstrap,
        );
        let scenario = async {
            let request = r#"{"id":7,"method":"thread/start","params":{"cwd":"/work","config":{"features.hooks":true}}}"#;
            tui.send(Message::text(request)).await.unwrap();
            let wire = daemon.next().await.unwrap().unwrap();
            assert_eq!(
                wire.to_text().unwrap(),
                bind_codex_thread_mcp(request, &opts, None).unwrap()
            );
            let reply = Message::text(
                r#"{"id":7,"result":{"thread":{"id":"native","cwd":"/work","turns":[]}}}"#,
            );
            daemon.send(reply.clone()).await.unwrap();
            assert_eq!(tui.next().await.unwrap().unwrap(), reply);
            assert!(read_bootstrap(home, "actor").await.is_some());
            let input = Message::text(r#"{ "method": "turn/start" }"#);
            tui.send(input.clone()).await.unwrap();
            assert_eq!(daemon.next().await.unwrap().unwrap(), input);
            assert!(read_bootstrap(home, "actor").await.is_none());
            let binary = Message::binary(vec![0, 255, 1]);
            daemon.send(binary.clone()).await.unwrap();
            assert_eq!(tui.next().await.unwrap().unwrap(), binary);
        };
        tokio::select! {
            result=pair=>panic!("unexpected close {result:?}"),
            result=timeout(Duration::from_secs(5),scenario)=>result.unwrap(),
        }
    }
}
