use super::*;
use std::fs;

#[test]
fn fleet_seed_skips_git_metadata_duplicates_and_prior_opinions() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = FleetPreferenceStore::new(dir.path());
    store.set_project("/removed", false).unwrap();
    let records = [
        "",
        "/repo/.git",
        ".git/modules",
        "/one",
        "/one",
        "/second",
        "/removed",
    ]
    .map(|cwd| json!({"cwd":cwd}));
    let mut probes = vec![];
    seed_fleet_projects(dir.path(), &records, |cwd| {
        probes.push(cwd.to_owned());
        Some(if cwd == "/removed" { cwd } else { "/root" }.into())
    })
    .unwrap();
    assert_eq!(probes, ["/one", "/second", "/removed"]);
    seed_fleet_projects(dir.path(), &records, |_| panic!("already seeded")).unwrap();
    let prefs = store.load().unwrap();
    assert!(prefs.migrated);
    assert_eq!(prefs.list_projects(), ["/root"]);
    assert!(!prefs.projects["/removed"]);
    assert_eq!(
        fs::read_to_string(dir.path().join("ui/fleet-preferences.jsonl"))
            .unwrap()
            .lines()
            .count(),
        3
    );
}

// Host-only. The child process has no test-harness signal handlers from a
// previous test. Pause inside bind rather than racing a 500 ms socket probe.
#[test]
fn socket_sigterm_during_bind_keeps_default_disposition() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use std::{
        os::unix::process::ExitStatusExt,
        process::Command,
        time::{Duration, Instant},
    };
    const CHILD: &str = "CD_TEST_STARTUP_BIND_BARRIER";
    if let Some(home) = std::env::var_os(CHILD) {
        let home = std::path::PathBuf::from(home);
        let paths = AppPaths {
            app_state_directory: home.join("state"),
            broker_socket_path: home.join("broker.sock"),
        };
        let startup = Startup::recover(paths).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(startup.listen(async |_, _| {
                fs::write(home.join("binding"), []).unwrap();
                tokio::time::sleep(Duration::from_secs(30)).await;
                panic!("SIGTERM swallowed during startup");
            }))
            .unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env("HOME", dir.path())
        .env(CHILD, dir.path())
        .args([
            "--exact",
            "lifecycle::startup_tests::socket_sigterm_during_bind_keeps_default_disposition",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !dir.path().join("binding").exists() {
        assert!(child.try_wait().unwrap().is_none());
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not reach bind");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM).unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    assert!(!dir.path().join("state/events.jsonl").exists());
}
