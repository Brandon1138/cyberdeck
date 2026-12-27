use super::*;
use crate::methods::leases::workers;
use std::os::unix::fs::PermissionsExt;

const FRAMES: &str = include_str!("../../../../../../../../tests/fixtures/compact-trust.json");
const AGENTS: &str = include_str!("../../../../../../tests/oracles/rt-agents/expected.json");

fn git(path: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/opt/homebrew/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("HOME", path)
        .current_dir(path)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "protocol.allow=never",
        ])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

fn repo(root: &Path) -> PathBuf {
    let path = root.join("work tree");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    git(&path, &["init", "-q"]);
    path.canonicalize().unwrap()
}

async fn install(core: &SessionCore, row: &Value) -> Arc<Terminal> {
    let terminal = Arc::new(Terminal::default());
    let session = core.registry().insert(row.clone(), false).unwrap();
    let id = text(&row["id"]);
    core.registry().adopt(id, terminal.clone()).unwrap();
    core.registry().finish_initialization(id, false).unwrap();
    core.registry().persist(&session).await.unwrap();
    terminal
}

fn emit(terminal: &Terminal, frame: &str) {
    let bytes = Bytes::from(format!("\x1b[2J\x1b[H{frame}"));
    *terminal.frame.lock() = bytes.clone();
    let sink = terminal.sink.lock().clone().unwrap();
    sink(RuntimeEvent::Output(bytes));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_trust_inspect_wait_and_control_share_one_live_decision() {
    let cases = jsjson::parse(FRAMES).unwrap();
    for (provider, peer) in [
        ("claude", false),
        ("codex", true),
        ("claude", true),
        ("codex", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let repo = repo(state);
        let cwd = repo.to_str().unwrap();
        let reg = registry(state);
        let core = reg.sessions().unwrap();
        let shared = core.sessions.shared.clone();
        let mut actor = retained(&repo);
        actor["kind"] = "orchestrator".into();
        let actor_process = install(&core, &actor).await;
        let actor_id = text(&actor["id"]);
        let mut binding = jsjson::parse(AGENTS).unwrap()["binding"].clone();
        binding["cwd"] = cwd.into();
        binding["sessionId"] = actor_id.into();
        binding["grant"]["subjectSessionId"] = actor_id.into();
        shared.bindings.lock().put(&binding).unwrap();
        let mut target = retained(&repo);
        target["provider"] = provider.into();
        target["kind"] = if peer { "orchestrator" } else { "worker" }.into();
        target["parentSessionId"] = actor_id.into();
        let id = text(&target["id"]);
        let process = install(&core, &target).await;
        if peer {
            binding["key"] = format!("fleet:peer:{id}").into();
            binding["kind"] = "peer".into();
            binding["sessionId"] = id.into();
            binding["provider"] = provider.into();
            binding["grant"]["subjectSessionId"] = id.into();
            shared.bindings.lock().put(&binding).unwrap();
        } else {
            workers::launch(shared, &target, &binding, None).unwrap();
        }
        let frame = |n: usize| text(&cases[provider][n]).replace("/repo/work tree", cwd);
        emit(&process, &frame(0));
        let first = core.worker_truth(id).unwrap();
        assert_eq!(first["state"], "blocked-modal", "{first}");
        assert_eq!(first["modalOpen"], true);
        assert_eq!(first["composerOccupied"], false);
        assert_eq!(first["modal"]["kind"], "workspace-trust");
        assert_eq!(first["modal"]["answers"][0]["id"], "trust", "{first}");
        let mut request = json!({"actorSessionId": actor_id, "reason":"fixture", "answer":"trust",
            "fingerprint": first["modal"]["fingerprint"]});
        let method = if peer {
            let query =
                json!({"actorSessionId":actor_id, "targetSessionId":id, "reason":"fixture"});
            let inspection = rpc_call(&reg, "agent.orchestrator.inspect", &query)
                .await
                .unwrap();
            assert_eq!(
                inspection["target"]["truth"]["modal"], first["modal"],
                "{inspection}"
            );
            request["targetSessionId"] = id.into();
            "agent.orchestrator.answerModal"
        } else {
            let wait = core
                .wait_for_worker_results(&[(id.into(), 1)], Duration::ZERO, 1000)
                .await
                .unwrap();
            assert_eq!(wait["results"][0]["status"], "needs-input", "{wait}");
            assert_eq!(wait["results"][0]["truth"]["modal"], first["modal"]);
            request["workerId"] = id.into();
            request["action"] = "answer_modal".into();
            "agent.worker.control"
        };
        let denied = rpc_call(&reg, method, &request).await.unwrap();
        assert_eq!(denied["code"], "MODAL_POLICY_DENIED", "{denied}");
        assert!(process.writes.lock().is_empty());
        rpc_call(&reg, "modal.answers", &json!({"root":cwd,"enabled":true}))
            .await
            .unwrap();
        emit(&process, &frame(1));
        let changed = rpc_call(&reg, method, &request).await.unwrap();
        assert_eq!(changed["code"], "MODAL_MISMATCH", "{changed}");
        request["fingerprint"] = changed["modal"]["fingerprint"].clone();
        emit(&process, &frame(1).replace(cwd, "/private/tmp"));
        assert!(
            core.worker_truth(id).unwrap()["modal"]["answers"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(process.writes.lock().is_empty());
        emit(&process, &frame(1));
        let pressed = rpc_call(&reg, method, &request).await.unwrap();
        assert_eq!(
            pressed["code"],
            if peer { "PRESSED" } else { "MODAL_ANSWERED" },
            "{pressed}"
        );
        let _ = rpc_call(&reg, method, &request).await.unwrap();
        let keys: &[u8] = if provider == "claude" { b"\r" } else { b"k\r" };
        assert_eq!(&*process.writes.lock(), &[Bytes::copy_from_slice(keys)]);
        let journal = fs::read_to_string(state.join("events.jsonl")).unwrap();
        assert_eq!(journal.matches("session.modal_answered").count(), 1);
        assert!(journal.contains(text(&request["fingerprint"])));
        process.exit();
        actor_process.exit();
        exited(core.registry(), id).await;
        exited(core.registry(), actor_id).await;
        core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn compact_trust_scope_is_registered_private_checkout_only() {
    let dir = tempfile::tempdir().unwrap();
    let main = repo(dir.path());
    git(
        &main,
        &[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "fixture",
            "--allow-empty",
        ],
    );
    let linked = dir.path().canonicalize().unwrap().join("linked");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    fs::set_permissions(&linked, fs::Permissions::from_mode(0o700)).unwrap();
    let clone = linked.clone();
    let main = main.clone();
    tokio::task::spawn_blocking(move || {
        let scope = |p: &Path| workspace::trust_root(p.to_str().unwrap());
        assert_eq!(scope(&main).as_deref(), main.to_str());
        assert_eq!(scope(&clone).as_deref(), main.to_str());
        let nested = clone.join("child");
        fs::create_dir(&nested).unwrap();
        assert!(scope(&nested).is_none());
        let alias = clone.with_file_name("alias");
        std::os::unix::fs::symlink(&clone, &alias).unwrap();
        assert!(scope(&alias).is_none());
        fs::set_permissions(&clone, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(scope(&clone).is_none());
        fs::set_permissions(&clone, fs::Permissions::from_mode(0o700)).unwrap();
        for file in [".claude/settings.json", ".codex/hooks.json", ".mcp.json"] {
            let path = clone.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "{}").unwrap();
            assert!(scope(&clone).is_none());
            fs::remove_file(path).unwrap();
        }
    })
    .await
    .unwrap();
}

#[test]
fn only_a_receipted_private_and_empty_new_folder_is_trusted() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let state = base.join("state");
    let id = uuid::Uuid::new_v4().to_string();
    let path = base.join(&id);
    let private = |p: &Path| {
        fs::create_dir_all(p).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
    };
    private(&path);
    let store = state.join("orchestration/created-workspaces");
    private(&store);
    let cwd = path.to_str().unwrap();
    let file = store.join(format!("{id}.json"));
    let allowed = || workspace::granted(&state, cwd);
    let vouch = |cwd: &str, ino: u64| {
        let dev = path.metadata().unwrap().dev().to_string();
        fs::write(
            &file,
            json!({"cwd":cwd,"dev":dev,"ino":ino.to_string()}).to_string(),
        )
        .unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let ino = path.metadata().unwrap().ino();

    assert!(!allowed(), "no receipt");
    vouch(cwd, ino);
    assert!(allowed());
    // Something to trust, however harmless its name.
    fs::write(path.join("notes.txt"), "").unwrap();
    assert!(!allowed());
    fs::remove_file(path.join("notes.txt")).unwrap();
    // Another directory, or another path, under the same receipt.
    vouch(cwd, ino + 1);
    assert!(!allowed());
    vouch("/somewhere/else", ino);
    assert!(!allowed());
    vouch(cwd, ino);
    for (target, loose, tight) in [(&path, 0o770, 0o700), (&store, 0o755, 0o700)] {
        fs::set_permissions(target, fs::Permissions::from_mode(loose)).unwrap();
        assert!(!allowed(), "{}", target.display());
        fs::set_permissions(target, fs::Permissions::from_mode(tight)).unwrap();
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!allowed());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(allowed());
    // A repository keeps the operator's repository grant as its only route.
    fs::create_dir(base.join(".git")).unwrap();
    assert!(!allowed());
    fs::remove_dir(base.join(".git")).unwrap();
    // A link to a receipted folder is not that folder.
    fs::remove_dir(&path).unwrap();
    let real = base.join("real");
    private(&real);
    std::os::unix::fs::symlink(&real, &path).unwrap();
    vouch(cwd, real.metadata().unwrap().ino());
    assert!(!allowed());
}

#[tokio::test]
async fn an_agents_own_new_empty_folder_is_trusted_for_one_launch() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let reg = registry(&base.join("state"));
    let core = reg.sessions().unwrap();
    let folder = |name: &str| {
        let path = base.join(name);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let older = folder("older");
    let born = older.metadata().unwrap().created().unwrap();
    let ms = |t: std::time::SystemTime| {
        t.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
    };
    let store = core.vouched.clone();
    let own = folder("smoke-20261227.ab12");
    let cwd = own.to_str().unwrap();
    let since = Some(ms(born));

    assert!(!store.allows(cwd), "nobody vouched");
    let held = store.hold(cwd, since).unwrap();
    let second = store.hold(cwd, since).unwrap();
    assert!(store.allows(cwd));
    // Two Orcs can start in one folder. The first to finish keeps the other.
    drop(held);
    assert!(store.allows(cwd));
    fs::write(own.join("AGENTS.md"), "").unwrap();
    assert!(!store.allows(cwd), "checked again before the write");
    assert!(store.hold(cwd, since).is_none());
    fs::remove_file(own.join("AGENTS.md")).unwrap();
    // Another directory at the same path is not the one that was vouched for.
    fs::rename(&own, base.join("moved")).unwrap();
    folder("smoke-20261227.ab12");
    assert!(!store.allows(cwd));
    fs::remove_dir(&own).unwrap();
    fs::rename(base.join("moved"), &own).unwrap();
    assert!(store.allows(cwd));
    drop(second);
    assert!(!store.allows(cwd), "one launch only");

    // Older than the agent's session, or no session time at all.
    assert!(
        store
            .hold(older.to_str().unwrap(), Some(ms(born) + 60_000))
            .is_none()
    );
    assert!(store.hold(cwd, None).is_none());
    // Shared, linked, or inside a repository.
    fs::set_permissions(&own, fs::Permissions::from_mode(0o770)).unwrap();
    assert!(store.hold(cwd, since).is_none());
    fs::set_permissions(&own, fs::Permissions::from_mode(0o700)).unwrap();
    let alias = base.join("alias");
    std::os::unix::fs::symlink(&own, &alias).unwrap();
    assert!(store.hold(alias.to_str().unwrap(), since).is_none());
    fs::create_dir(base.join(".git")).unwrap();
    assert!(store.hold(cwd, since).is_none());
    fs::remove_dir(base.join(".git")).unwrap();

    // Only a live session known to this broker can vouch.
    assert!(
        core.vouch("11111111-1111-4111-8111-111111111111", cwd)
            .is_none()
    );
    let mut agent = json!({"id":"22222222-2222-4222-8222-222222222222","provider":"codex","kind":"orchestrator",
        "cwd":base,"generation":1,"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z",
        "executionState":"active","attachmentState":"detached","pid":1,"exitCode":null,"childIds":[]});
    core.registry().insert(agent.clone(), false).unwrap();
    assert!(core.vouch(text(&agent["id"]), cwd).is_some());
    assert!(!store.allows(cwd));
    agent["id"] = "33333333-3333-4333-8333-333333333333".into();
    agent["createdAt"] = "2999-01-01T00:00:00.000Z".into();
    core.registry().insert(agent.clone(), false).unwrap();
    assert!(core.vouch(text(&agent["id"]), cwd).is_none());
}
