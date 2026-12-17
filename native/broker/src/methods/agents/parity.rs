//! Drive real registration, startup recovery and post-commit observers against
//! the checked-in TS broker goldens. No launch, listener or user state.
use crate::{
    jsjson,
    lifecycle::Startup,
    paths::AppPaths,
    protocol::{ClientFrame, RequestFrame, ServerFrame},
    server::{Connection, ShutdownReason},
};
use serde_json::value::RawValue;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

// Exercise already-warm readers in the same process, before the shutdown
// digest. These read-only probes do not advance the parity wire sequence.
async fn reports(startup: &Startup, connection: &Connection) -> usize {
    let params = serde_json::json!({"runId":"00000000-0000-4000-8000-000000000002"});
    let request = ClientFrame::Request(RequestFrame {
        id: 1000,
        method: "activity.read".into(),
        params: RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
    });
    let ServerFrame::Response {
        outcome: Ok(page), ..
    } = startup.methods.dispatch(connection, request).await
    else {
        panic!("no activity response")
    };
    page["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["coordination"]["reportId"] == "parity-progress")
        .count()
}

async fn compare(name: &str) {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new("node")
        .args([
            "--import",
            "tsx",
            "tests/oracles/p2-close/dispatch.ts",
            name,
        ])
        .env_clear()
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .env("TSX_DISABLE_CACHE", "1")
        .env("PATH", std::env::var_os("PATH").unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut pipe = child.stdin.take().unwrap();
    let line = lines.next().expect("TS seed").unwrap();
    let seed = jsjson::document(&line).unwrap();
    let paths = AppPaths {
        app_state_directory: seed["state"].as_str().unwrap().into(),
        broker_socket_path: seed["socket"].as_str().unwrap().into(),
    };
    assert!(paths.app_state_directory.starts_with("/tmp"));
    // Match run_broker. Synchronous recovery drives the session ledger
    // futures internally. Blocking the current-thread test reactor here
    // can strand a cooperative yield on a large catalog.
    let startup = tokio::task::spawn_blocking(move || {
        let startup = Startup::recover(paths).unwrap();
        startup.started().unwrap();
        startup
    })
    .await
    .unwrap();
    let (connection, mut events) = Connection::new();
    let (watch, mut invalidations) = Connection::new();
    let subscribed = matches!(name, "p2-report" | "p2-lease" | "p2-handoff");
    if subscribed {
        let subscribe = ClientFrame::Request(RequestFrame {
            id: 500,
            method: "fleet.subscribe".into(),
            params: RawValue::from_string("{}".into()).unwrap(),
        });
        assert!(matches!(
            startup.methods.dispatch(&watch, subscribe).await,
            ServerFrame::Response { outcome: Ok(_), .. }
        ));
    }
    if name == "p2-report" {
        assert_eq!(reports(&startup, &connection).await, 0);
    }
    for line in lines {
        let p = jsjson::document(&line.unwrap()).unwrap();
        if p.is_null() {
            break;
        }
        let request = ClientFrame::Request(RequestFrame {
            id: p["id"].as_u64().unwrap(),
            method: p["method"].as_str().unwrap().into(),
            params: RawValue::from_string(jsjson::stringify(&p["params"]).unwrap()).unwrap(),
        });
        let result = startup.methods.dispatch(&connection, request).await;
        if name == "p2-report" && p["method"] == "worker.event.submit" {
            let committed = matches!(&result, ServerFrame::Response { outcome: Ok(_), .. });
            assert_eq!(reports(&startup, &connection).await, usize::from(committed));
        }
        if subscribed {
            let mutation = matches!(
                p["method"].as_str(),
                Some("agent.lease.control" | "worker.event.submit" | "fleet.workerHandoff")
            );
            let expected =
                mutation && matches!(&result, ServerFrame::Response { outcome: Ok(_), .. });
            if expected {
                let frame =
                    tokio::time::timeout(std::time::Duration::from_secs(3), invalidations.recv())
                        .await
                        .expect("missing Fleet invalidation");
                assert_eq!(frame, Some(ServerFrame::FleetInvalidated));
            }
            tokio::time::sleep(std::time::Duration::from_millis(130)).await;
            assert!(
                invalidations.try_recv().is_err(),
                "spurious or duplicate invalidation {name}"
            );
        }
        let mut pushes = Vec::new();
        while let Ok(event) = events.try_recv() {
            pushes.push(event);
        }
        #[derive(serde::Serialize)]
        struct Reply {
            frame: crate::protocol::ServerFrame,
            pushes: Vec<crate::protocol::ServerFrame>,
        }
        impl crate::protocol::WireFrame for Reply {}
        pipe.write_all(
            &crate::protocol::encode_frame(&Reply {
                frame: result,
                pushes,
            })
            .unwrap(),
        )
        .unwrap();
    }
    tokio::task::spawn_blocking(move || startup.shutdown(ShutdownReason::Sigterm))
        .await
        .unwrap()
        .unwrap();
    let _ = writeln!(pipe, "\"closed\"");
    drop(pipe);
    assert!(child.wait().unwrap().success(), "{name}");
}

macro_rules! parity {
    ($($test:ident => $name:literal),*) => {$(
        #[tokio::test]
        async fn $test() { compare($name).await }
    )*};
}
parity!(agents => "agents", detach => "p2-detach", lease => "p2-lease", report => "p2-report", withdraw => "p2-withdraw",
    frozen => "p2-frozen", resume => "p2-resume");

// Discover by declared phase. In particular, preferences-write has no p2-
// prefix. Keep the seven regressions above in the default suite.
async fn surrounding(phase: u64, exclude: &[&str]) {
    let cases = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test/fixtures/broker-parity/scenarios");
    let mut names = Vec::new();
    for file in std::fs::read_dir(cases).unwrap() {
        let file = file.unwrap();
        let name = file.file_name().into_string().unwrap();
        let Some(name) = name.strip_suffix(".json") else {
            continue;
        };
        if exclude.contains(&name) {
            continue;
        }
        let body = std::fs::read_to_string(file.path()).unwrap();
        if jsjson::document(&body).unwrap()["phase"] == phase {
            names.push(name.to_owned());
        }
    }
    names.sort();
    assert!(!names.is_empty());
    for name in names {
        eprintln!("Checking phase {phase} {name}");
        compare(&name).await;
    }
}

#[tokio::test]
#[ignore = "extended phase-two dispatch comparisons"]
async fn surrounding_writes() {
    surrounding(
        2,
        &[
            "p2-detach",
            "p2-lease",
            "p2-report",
            "p2-withdraw",
            "p2-frozen",
            "p2-resume",
        ],
    )
    .await;
}

#[tokio::test]
#[ignore = "extended phase-one dispatch comparisons except the default agents case"]
async fn surrounding_reads() {
    surrounding(1, &["agents"]).await;
}
