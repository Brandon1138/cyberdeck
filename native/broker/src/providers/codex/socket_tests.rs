//! Host only. All endpoints are throwaway Unix sockets with a synthetic daemon.
use super::super::CyberdeckMcpLaunch;
use super::{remote_bootstrap::read_bootstrap, remote_mcp_bridge::*, remote_thread_readiness::*};
use crate::jsjson;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::UnixListener, time::timeout};
use tokio_tungstenite::{
    accept_async,
    tungstenite::{Message, protocol::WebSocketConfig},
};

fn server() -> (tempfile::TempDir, PathBuf, UnixListener) {
    let temp = tempfile::Builder::new()
        .prefix("cd-b")
        .tempdir_in("/tmp")
        .unwrap();
    let dir = temp.path().join("app-server-control");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("app-server-control.sock");
    let listener = UnixListener::bind(&path).unwrap();
    (temp, path, listener)
}
async fn accept(server: &UnixListener) -> Socket {
    accept_async(server.accept().await.unwrap().0)
        .await
        .unwrap()
}
async fn read(ws: &mut Socket) -> Value {
    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    jsjson::parse(msg.to_text().unwrap()).unwrap()
}
async fn write(ws: &mut Socket, v: Value) {
    ws.send(Message::text(jsjson::stringify(&v).unwrap()))
        .await
        .unwrap();
}
fn options(home: &Path) -> BridgeOptions {
    BridgeOptions {
        session_id: "actor".into(),
        home_directory: home.into(),
        developer_instructions: Some("keep".into()),
        socket_root: Some(home.join("s")),
        mcp: Some(CyberdeckMcpLaunch {
            node_path: "/node".into(),
            cli_path: "/cli.js".into(),
        }),
        reader: super::effective_instructions::ReaderCommand {
            executable: "/bin/false".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn socket_codex_bridge_roundtrip_revoke_and_close() {
    let (temp, path, server) = server();
    let (open, probe) = tokio::join!(
        open_codex_remote_mcp_bridge(options(temp.path())),
        accept(&server)
    );
    drop(probe);
    let mut bridge = open.unwrap();
    let addr = PathBuf::from(bridge.address.strip_prefix("unix://").unwrap());
    let mut client = connect(&addr, WebSocketConfig::default()).await.unwrap();
    let mut native = accept(&server).await;
    write(&mut client,json!({"id":4,"method":"thread/start","params":{"cwd":"/work","config":{"features.hooks":true}}})).await;
    let bound = read(&mut native).await;
    assert_eq!(
        bound["params"]["developerInstructions"],
        "keep\n\n[cyberdeck-native-session:actor]"
    );
    assert_eq!(bound["params"]["config"]["features.hooks"], false);
    assert_eq!(
        bound["params"]["config"]["mcp_servers.cyberdeck"]["args"][3],
        "actor"
    );
    let start = json!({"id":4,"result":{"thread":{"id":"native","cwd":"/work","turns":[]}}});
    write(&mut native, start.clone()).await;
    assert_eq!(read(&mut client).await, start);
    assert!(read_bootstrap(temp.path(), "actor").await.is_some());
    let turn = json!({"id":5,"method":"turn/start","params":{"threadId":"native"}});
    write(&mut client, turn.clone()).await;
    assert_eq!(read(&mut native).await, turn);
    assert!(read_bootstrap(temp.path(), "actor").await.is_none());
    let binary = Message::binary(vec![0, 255, 42]);
    native.send(binary.clone()).await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        binary
    );
    bridge.close().await.unwrap();
    bridge.close().await.unwrap();
    assert!(!addr.exists());
    assert!(path.exists());
}

#[tokio::test]
async fn socket_codex_probe_failure_leaves_no_listener() {
    let tmp = tempfile::Builder::new()
        .prefix("cd-b")
        .tempdir_in("/tmp")
        .unwrap();
    assert!(
        open_codex_remote_mcp_bridge(options(tmp.path()))
            .await
            .is_err()
    );
    assert!(!tmp.path().join("s").exists());
}

#[tokio::test]
async fn socket_codex_remote_queries_are_read_only() {
    let (temp, path, server) = server();
    let limit = Some(Duration::from_secs(5));
    let native = tokio::spawn(async move {
        for (method, result) in [
            ("thread/loaded/list", json!({"data":[],"nextCursor":null})),
            ("thread/loaded/list", json!({"data":[]})),
            (
                "thread/read",
                json!({"thread":{"id":"a","cwd":"/work","path":"/log","status":{"type":"idle"},"canAcceptDirectInput":true}}),
            ),
        ] {
            let mut ws = accept(&server).await;
            let init = read(&mut ws).await;
            assert_eq!(init["method"], "initialize");
            write(&mut ws, json!({"id":1,"result":{}})).await;
            assert_eq!(read(&mut ws).await, json!({"method":"initialized"}));
            let request = read(&mut ws).await;
            assert_eq!(request["method"], method);
            if method == "thread/read" {
                assert_eq!(
                    request["params"],
                    json!({"threadId":"a","includeTurns":false})
                );
            }
            write(&mut ws, json!({"id":2,"result":result})).await;
        }
    });
    assert!(codex_daemon_has_no_loaded_threads(&path, limit).await);
    assert!(!codex_daemon_has_no_loaded_threads(&path, limit).await);
    let input = Readiness {
        home_directory: temp.path(),
        native_session_id: "a",
        cwd: "/work",
        transcript_path: Path::new("/log"),
        fresh_bootstrap: false,
    };
    assert!(read_codex_remote_idle(&input, limit).await);
    native.await.unwrap();
}
#[tokio::test]
async fn socket_codex_launcher_preserves_child_exit_and_cleans_up() {
    let (tmp, path, server) = server();
    let options = options(tmp.path());
    let mut env = super::super::Environment::new();
    env.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());
    let args = [
        "-c",
        r#"case "$1" in unix://*/remote.sock) exit 7;; *) exit 9;; esac"#,
        "--remote",
        "unix://",
    ]
    .map(String::from);
    let launcher = super::remote_mcp_launch::launch_with("/bin/sh", options, args.into(), &env);
    let (result, _) = tokio::join!(launcher, accept(&server));
    assert_eq!(result.unwrap(), 7);
    assert!(path.exists());
    assert_eq!(std::fs::read_dir(tmp.path().join("s")).unwrap().count(), 0);
}
