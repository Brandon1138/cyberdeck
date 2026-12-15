use rusqlite::Connection;
use serde_json::Value;
use std::fs;
use std::process::Command;

fn broker(home: &std::path::Path) -> Command {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cyberdeck-broker"));
    child.env_clear().env("HOME", home);
    child
}

#[test]
fn version_matches_package_and_never_opens_state() {
    let home = tempfile::tempdir().unwrap();
    let output = broker(home.path()).arg("--version").output().unwrap();
    assert!(output.status.success());
    let package: Value = serde_json::from_str(include_str!("../../../package.json")).unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{}\n", package["version"].as_str().unwrap())
    );
    assert!(output.stderr.is_empty());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn startup_lock_precedes_config_and_releases_after_failure() {
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join("state");
    let file = home.path().join("ordinary-file");
    fs::create_dir(&state).unwrap();
    fs::write(&file, "keep").unwrap();
    fs::write(state.join("config.json"), "{").unwrap();
    let db = Connection::open(state.join("broker.lock.sqlite")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let run = || {
        let output = broker(home.path())
            .arg("--socket-path")
            .arg(&file)
            .arg("--state-dir")
            .arg(&state)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(run().contains("A Cyberdeck broker is already starting or running"));
    db.execute_batch("ROLLBACK").unwrap();
    let config = state.join("config.json");
    for source in [
        "{",
        r#"{"replayBytes":0}"#,
        r#"{"sentry":{"enabled":true}}"#,
        r#"{"containerRuntime":{}}"#,
    ] {
        fs::write(&config, source).unwrap();
        assert_eq!(
            run(),
            format!(
                "Error: Invalid Cyberdeck broker config at {}\n",
                config.display()
            )
        );
        assert!(!state.join("events.jsonl").exists());
        db.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
    }
    fs::remove_file(state.join("config.json")).unwrap();
    assert!(run().contains("Refusing to remove non-socket path"));
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), "keep");
    assert!(!state.join("events.jsonl").exists());
}
