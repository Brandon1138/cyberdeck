use super::*;
use tokio::time::Instant;
const WINDOW: Duration = Duration::from_secs(70);

#[tokio::test]
async fn reply_then_held_message_is_not_provider_startup() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let process = fake_cursor(&core);
    let row = cursor_row(dir.path());
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    core.registry().adopt(id, process.clone()).unwrap();
    {
        let mut r = session.lock();
        r.record["provider"] = "claude".into();
        r.readiness = Default::default();
        r.readiness.started_at = Instant::now() - WINDOW;
        r.native_activity = Some(ProviderTerminalActivity::Unknown);
        r.delivery_held = true;
    }
    let startup = core.worker_truth(id).unwrap();
    assert_eq!(startup["state"], "stalled", "{startup}");
    assert_eq!(startup["stallKind"], "startup");
    {
        let mut r = session.lock();
        r.completed_turns = 3;
        r.canonical_turns = 3;
        r.native_turn_settled = true;
    }
    let t = core.worker_truth(id).unwrap();
    assert_eq!(t["state"], "unknown", "{t}");
    assert_eq!(t["inputReadiness"], "delivery-held");
    assert_eq!(t["lastConfirmed"]["state"], "stalled");
    assert!(text(&t["detail"]).contains("3 settled"));
    assert!(t.get("stalledForSeconds").is_none());
    assert_eq!(t["taskOutcome"], "unknown");
    assert!(session.lock().delivery_hold().is_some());
    {
        let mut r = session.lock();
        r.delivery_held = false;
        r.native_turn_settled = false;
    }
    let t = core.worker_truth(id).unwrap();
    assert_eq!(t["inputReadiness"], "unconfirmed");
    assert_eq!(t["terminal"], false);
    session.lock().composer.modal_open = true;
    assert_eq!(core.worker_truth(id).unwrap()["state"], "blocked-modal");
    {
        let mut r = session.lock();
        r.composer.modal_open = false;
        r.composer.occupied = true;
    }
    assert_eq!(core.worker_truth(id).unwrap()["state"], "blocked-composer");
    {
        let mut r = session.lock();
        r.composer.occupied = false;
        r.composer.input_ready = Some(true);
        r.native_activity = Some(ProviderTerminalActivity::AwaitingInput);
        let composer = r.composer.clone();
        r.readiness
            .observe("claude", ProviderTerminalActivity::AwaitingInput, &composer);
    }
    let ready = core.worker_truth(id).unwrap();
    assert_eq!(ready["state"], "idle");
    assert_eq!(ready["completedTurns"], 3);
    assert!(ready.get("inputReadiness").is_none());
    // Both projections must reject a delayed row from a different process.
    let current = session.lock().record.clone();
    let observe = core.sessions.shared.observe.get().unwrap();
    assert_eq!(observe(id, &current).unwrap().1, ready);
    for field in ["generation", "pid"] {
        let mut stale = current.clone();
        stale[field] = (current[field].as_u64().unwrap_or_default() + 1).into();
        assert!(observe(id, &stale).is_none(), "{field}");
    }
    assert!(process.writes.lock().is_empty());
    process.exit();
    exited(core.registry(), id).await;
    assert!(observe(id, &current).is_none());
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn moving_replay_is_progress_until_a_native_version_takes_over() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let process = fake_cursor(&core);
    let row = cursor_row(dir.path());
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    let epoch = core.registry().adopt(id, process.clone()).unwrap();
    process.emit(READY);
    process.emit(WORK);
    for n in 0..70 {
        let mut r = session.lock();
        r.stall_since = Instant::now() - WINDOW;
        r.replay
            .append(&format!("\x1b[2J\x1b[Hline {n}\r\nctrl+c to stop"));
        r.refresh();
        core.output(&mut r);
        drop(r);
        assert_eq!(core.worker_truth(id).unwrap()["state"], "working");
    }
    session.lock().stall_since = Instant::now() - WINDOW;
    let quiet = core.worker_truth(id).unwrap();
    assert_eq!(quiet["state"], "stalled");
    assert_eq!(quiet["stallKind"], "no-progress");
    session.lock().gate.observed_working = false;
    assert_eq!(core.worker_truth(id).unwrap()["state"], "working");
    {
        let mut r = session.lock();
        r.gate.observed_working = true;
        r.native_turn_settled = true;
    }
    assert_eq!(core.worker_truth(id).unwrap()["state"], "working");
    let cwd = dir.path().to_str().unwrap();
    let project = dir
        .path()
        .join("projects")
        .join(store::transcript_lines::claude_project_slug(cwd));
    fs::create_dir_all(&project).unwrap();
    let path = project.join(format!("{id}.jsonl"));
    fs::write(&path, "{}\n").unwrap();
    {
        let mut r = session.lock();
        r.record["provider"] = "claude".into();
        r.native_turn_settled = false;
    }
    core.stage(Stage::Reconcile, session.clone(), epoch)
        .await
        .unwrap();
    {
        let mut r = session.lock();
        r.stall_since = Instant::now() - WINDOW;
        r.replay.append("cosmetic redraw");
        core.output(&mut r);
        assert!(r.stall_since.elapsed() >= WINDOW);
    }
    fs::write(&path, "{}\n{}\n").unwrap();
    core.stage(Stage::Reconcile, session.clone(), epoch)
        .await
        .unwrap();
    assert!(session.lock().stall_since.elapsed() < WINDOW);
    process.exit();
    exited(core.registry(), id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn stalled_wait_reports_live_token_count() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let process = fake_cursor(&core);
    let row = cursor_row(dir.path());
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    core.registry().adopt(id, process.clone()).unwrap();
    process.emit(READY);
    process.emit("\x1b[2J\x1b[H122 tokens\r\nctrl+c to stop");
    core.registry().persist(&session).await.unwrap();
    session.lock().stall_since = Instant::now() - WINDOW;
    let wait = core
        .wait_for_worker_results(&[(id.into(), 1)], Duration::ZERO, 1000)
        .await
        .unwrap();
    let result = &wait["results"][0];
    assert_eq!(result["status"], "stalled", "{wait}");
    assert_eq!(
        result["tokenCount"],
        oracle()["stall"]["reading"]["stalled"]["tokenCount"]
    );
    assert!(result["truth"].get("tokenCount").is_none());
    process.exit();
    exited(core.registry(), id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn scout_wait_uses_verified_live_card_and_record_time_across_catalog_delay() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let process = fake_cursor(&core);
    let mut row = cursor_row(work.path());
    let id = text(&row["id"]).to_owned();
    row["profile"] = "scout".into();
    row["scout"] = core.init_scout(&id, &row).await.unwrap();
    let hash = "a".repeat(64);
    row["scout"]["workspaceStateHash"] = hash.clone().into();
    core.workspaces.ready(text(&row["cwd"]), hash);
    let session = core.registry().insert(row, false).unwrap();
    core.registry().adopt(&id, process.clone()).unwrap();
    core.registry().persist(&session).await.unwrap();
    let answer = "CYBERDECK_SCOUT_CARD_BEGIN\nQUESTION\nWhat changed?\nVERDICT\nSUPPORTED\nBASIS\ndirect source\nFINDING\nA finding\nEVIDENCE\n- A line\nCOVERAGE\nOne file\nCYBERDECK_SCOUT_CARD_END\nCYBERDECK_SCOUT_EVIDENCE_BEGIN\nDetails\nCYBERDECK_SCOUT_EVIDENCE_END";
    let frame=jsjson::stringify(&json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":answer}]}})).unwrap()+"\n";
    let card = card::capture(root, &id, frame.as_bytes()).unwrap().unwrap();
    assert_eq!(card.state, "complete");
    // collect() reads this exact verified artifact at exit. No early stream capture.
    let owner = core.clone();
    let release = park(move |wait| {
        let _lock = owner.writers.catalog.lock();
        wait()
    })
    .await;
    let before = now();
    process.exit();
    until(|| session.lock().completed_turns == 1).await;
    let waiting = core
        .wait_for_worker_results(&[(id.clone(), 1)], Duration::ZERO, 2000)
        .await
        .unwrap();
    let terminal_was_published = !session.lock().record["exitCode"].is_null();
    release.send(()).unwrap();
    exited(core.registry(), &id).await;
    let after = core
        .wait_for_worker_results(&[(id.clone(), 1)], Duration::ZERO, 2000)
        .await
        .unwrap();
    assert!(!terminal_was_published);
    let mut at = None;
    for result in [&waiting["results"][0], &after["results"][0]] {
        assert_eq!(result["status"], "completed", "{result}");
        assert_eq!(result["text"], card.body);
        assert_eq!(result["terminalState"], "complete");
        assert_eq!(result["provenance"], "terminal-replay");
        let timestamp = text(&result["completedAt"]);
        assert!(timestamp >= before.as_str());
        assert_eq!(*at.get_or_insert(timestamp), timestamp);
    }
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_version_ignores_repaints_even_across_a_read_failure() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let row = retained(dir.path());
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    let project = dir
        .path()
        .join("projects")
        .join(store::transcript_lines::claude_project_slug(text(
            &row["cwd"],
        )));
    fs::create_dir_all(&project).unwrap();
    let path = project.join(format!("{id}.jsonl"));
    fs::write(&path, "{}\n").unwrap();
    core.stage(Stage::Reconcile, session.clone(), 0)
        .await
        .unwrap();
    session.lock().stall_since = Instant::now() - WINDOW;
    let since = session.lock().stall_since;
    {
        let mut r = session.lock();
        r.replay.append_bytes(b"repaint");
        r.activity = ProviderTerminalActivity::Working;
        r.gate.observed_working = true;
        core.output(&mut r);
        assert_eq!(r.stall_since, since);
    }
    fs::remove_file(&path).unwrap();
    core.stage(Stage::Reconcile, session.clone(), 0)
        .await
        .unwrap();
    assert_eq!(session.lock().stall_since, since);
    fs::write(&path, "{}\n{}\n").unwrap();
    core.stage(Stage::Reconcile, session.clone(), 0)
        .await
        .unwrap();
    assert!(session.lock().stall_since > since);
}
