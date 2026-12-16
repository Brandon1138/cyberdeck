//! Bounded probes only. Neither request loads or resumes a thread.
use super::{ProviderError, Result};
use crate::jsjson;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::{net::UnixStream, time::timeout};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

pub(super) type Socket = WebSocketStream<UnixStream>;
pub(super) async fn connect(path: &Path, config: WebSocketConfig) -> Result<Socket> {
    // HTTP Host only. The transport is always this Unix socket.
    let stream = UnixStream::connect(path)
        .await
        .map_err(|e| ProviderError::io_at(e, "connect", path))?;
    Ok(
        client_async_with_config("ws://localhost", stream, Some(config))
            .await?
            .0,
    )
}

pub struct Readiness<'a> {
    pub home_directory: &'a Path,
    pub native_session_id: &'a str,
    pub cwd: &'a str,
    pub transcript_path: &'a Path,
    pub fresh_bootstrap: bool,
}

pub async fn read_codex_remote_idle(input: &Readiness<'_>, limit: Option<Duration>) -> bool {
    let path = input
        .home_directory
        .join("app-server-control/app-server-control.sock");
    bounded(&path, Some(input), limit).await
}
pub async fn codex_daemon_has_no_loaded_threads(path: &Path, limit: Option<Duration>) -> bool {
    bounded(path, None, limit).await
}
async fn bounded(path: &Path, input: Option<&Readiness<'_>>, limit: Option<Duration>) -> bool {
    matches!(
        timeout(limit.unwrap_or(Duration::from_secs(1)), probe(path, input)).await,
        Ok(Ok(true))
    )
}

async fn send(socket: &mut Socket, frame: Value) -> Result<()> {
    socket
        .send(Message::text(jsjson::stringify(&frame)?))
        .await?;
    Ok(())
}

async fn probe(path: &Path, input: Option<&Readiness<'_>>) -> Result<bool> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(1024 * 1024))
        .max_frame_size(Some(1024 * 1024));
    let mut socket = connect(path, config).await?;
    let name = if input.is_some() {
        "cyberdeck_readiness"
    } else {
        "cyberdeck_legacy_retirement"
    };
    send(&mut socket,json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":name,"version":"1"},"capabilities":null}})).await?;
    let mut initialized = false;
    while let Some(message) = socket.next().await {
        let text = match message? {
            Message::Text(s) => s,
            Message::Close(_) => return Ok(false),
            _ => continue,
        };
        let frame = jsjson::document(&text)?;
        if frame.is_null() {
            return Ok(false);
        }
        if !initialized && frame["id"] == 1 {
            if frame.get("error").is_some() || frame.get("result").is_none() {
                return Ok(false);
            }
            initialized = true;
            send(&mut socket, json!({"method":"initialized"})).await?;
            let request = match input {
                Some(i) => {
                    json!({"id":2,"method":"thread/read","params":{"threadId":i.native_session_id,"includeTurns":false}})
                }
                None => json!({"id":2,"method":"thread/loaded/list","params":{}}),
            };
            send(&mut socket, request).await?;
        } else if initialized && frame["id"] == 2 {
            if frame.get("error").is_some() {
                return Ok(false);
            }
            return match input {
                Some(i) => Ok(idle(&frame["result"]["thread"], i).await),
                None => Ok(empty(&frame["result"])),
            };
        }
    }
    Err(ProviderError::new("Codex daemon closed"))
}

fn empty(result: &Value) -> bool {
    result["data"].as_array().is_some_and(Vec::is_empty)
        && result.get("nextCursor") == Some(&Value::Null)
}
async fn idle(t: &Value, i: &Readiness<'_>) -> bool {
    if t["id"] != i.native_session_id
        || t["cwd"] != i.cwd
        || t["status"]["type"] != "idle"
        || t["canAcceptDirectInput"] != true
    {
        return false;
    }
    if i.fresh_bootstrap {
        return t["preview"] == ""
            && t.get("forkedFromId") == Some(&Value::Null)
            && t["ephemeral"] == false
            && t["createdAt"].as_f64().is_some_and(|n| n > 0.0)
            && t["createdAt"] == t["updatedAt"];
    }
    let Some(path) = t["path"].as_str() else {
        return false;
    };
    if path == i.transcript_path.to_string_lossy() {
        return true;
    }
    let paths = tokio::try_join!(
        tokio::fs::canonicalize(path),
        tokio::fs::canonicalize(i.transcript_path)
    );
    matches!(paths,Ok((a,b)) if a==b)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn idle_requires_exact_identity_and_proof() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let alias = dir.path().join("alias");
        std::fs::write(&log, b"fixture").unwrap();
        std::os::unix::fs::symlink(&log, &alias).unwrap();
        let mut i = Readiness {
            home_directory: dir.path(),
            native_session_id: "native",
            cwd: "/x",
            transcript_path: &log,
            fresh_bootstrap: false,
        };
        let mut t = json!({"id":"native","cwd":"/x","path":alias,"status":{"type":"idle"},"canAcceptDirectInput":true});
        assert!(idle(&t, &i).await);
        t["path"] = "/different".into();
        assert!(!idle(&t, &i).await);
        i.fresh_bootstrap = true;
        assert!(!idle(&t, &i).await);
        for (k, v) in [
            ("preview", json!("")),
            ("ephemeral", false.into()),
            ("createdAt", 1.into()),
            ("updatedAt", 1.into()),
            ("forkedFromId", Value::Null),
        ] {
            t[k] = v;
        }
        assert!(idle(&t, &i).await);
        for (k, v) in [
            ("id", json!("foreign")),
            ("preview", json!("work")),
            ("ephemeral", true.into()),
            ("createdAt", 0.into()),
            ("updatedAt", 2.into()),
            ("forkedFromId", json!("fork")),
            ("canAcceptDirectInput", false.into()),
        ] {
            let mut changed = t.clone();
            changed[k] = v;
            assert!(!idle(&changed, &i).await);
        }
        assert!(empty(&json!({"data":[],"nextCursor":null})));
        for v in [
            json!({"data":[]}),
            json!({"data":[],"nextCursor":"more"}),
            json!({"data":[1],"nextCursor":null}),
        ] {
            assert!(!empty(&v));
        }
    }
}
