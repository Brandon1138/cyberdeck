use super::*;
use bytes::Bytes;

#[derive(Default)]
struct Screen(Mutex<Bytes>);
impl ProviderSessionTerminal for Screen {
    fn snapshot(&self) -> Bytes {
        self.0.lock().clone()
    }
    fn write(&self, _: Bytes) -> Result<()> {
        unreachable!()
    }
}
impl SessionRuntime for Screen {
    fn pid(&self) -> u32 {
        0
    }
    fn kill(&self, _: Option<nix::sys::signal::Signal>) -> Result<()> {
        unreachable!()
    }
    fn resize(&self, _: u16, _: u16) -> Result<()> {
        unreachable!()
    }
    fn subscribe(&self, _: Sink) -> (Bytes, Subscription) {
        unreachable!()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debounced_screens_keep_their_own_text_while_writer_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let mut row = retained(dir.path());
    row["provider"] = "cursor".into();
    let id = text(&row["id"]);
    let session = core.registry().insert(row.clone(), false).unwrap();
    let screen = Arc::new(Screen::default());
    session.lock().handle = Some(screen.clone());
    let show = |frame: &'static str| {
        let mut r = session.lock();
        *screen.0.lock() = Bytes::from_static(frame.as_bytes());
        r.revision += 1;
        r.activity = ProviderTerminalActivity::AwaitingInput;
        r.gate.observed_working = true;
        core.output(&mut r);
    };
    let frozen = || async {
        tokio::time::timeout(Duration::from_secs(3), async {
            while session.lock().gate.observed_working {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    };
    let (release, wait) = std::sync::mpsc::channel();
    let (held, start) = tokio::sync::oneshot::channel();
    let owner = core.clone();
    let lock = tokio::task::spawn_blocking(move || {
        let _guard = owner.sessions.shared.transcript.lock();
        held.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    start.await.unwrap();
    show("first frozen answer");
    frozen().await;
    let owner = core.clone();
    let live = session.clone();
    let reconcile = tokio::spawn(async move { owner.stage(Stage::Reconcile, live, 0).await });
    show("later frozen answer");
    frozen().await;
    assert_eq!(session.lock().gate.deferred, 2);
    *screen.0.lock() = Bytes::from_static(b"unrelated redraw");
    release.send(()).unwrap();
    lock.await.unwrap();
    assert!(reconcile.await.unwrap().unwrap());
    let ledger = core.ledger(id).unwrap();
    assert_eq!(ledger["completedTurns"], 2, "{ledger}");
    assert_eq!(ledger["canonicalTurns"], 0);
    for (i, body) in ["first frozen answer", "later frozen answer"]
        .iter()
        .enumerate()
    {
        assert_eq!(ledger["turns"][i]["text"], *body);
        assert_eq!(ledger["turns"][i]["data"]["turnNumber"], i + 1);
    }
    {
        let mut r = session.lock();
        assert_eq!(r.latest_result.as_deref(), Some("later frozen answer"));
        r.handle = None;
        r.record["exitCode"] = 0.into();
    }
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn host_continuity_only_records_complete_bound_messages_once() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reg = registry(root);
    let core = reg.sessions().unwrap();
    let seed = jsjson::parse(include_str!(
        "../../../../../tests/oracles/p2-strigoi/inventory.json"
    ))
    .unwrap();
    let journal = "orchestration/strigoi/records.jsonl";
    let history = text(&seed["before"][journal]["body"]);
    let record = jsjson::parse(history).unwrap();
    let id = text(&record["state"]["activeBinding"]["sessionId"]);
    fs::create_dir_all(root.join("orchestration/strigoi")).unwrap();
    fs::write(root.join(journal), history).unwrap();
    let cwd = root.to_str().unwrap();
    let project = root
        .join("projects")
        .join(store::transcript_lines::claude_project_slug(cwd));
    fs::create_dir_all(&project).unwrap();
    let path = project.join(format!("{id}.jsonl"));
    let mut file = fs::File::create(&path).unwrap();
    let mut input = CaptureWorkerTurns {
        session_id: id.into(),
        cwd: cwd.into(),
        provider: "claude".into(),
        created_at: now(),
        turn_number: 1,
        allow_fallback: Some(false),
        ..Default::default()
    };
    let message = |body: &str| {
        jsjson::stringify(&json!({"type":"user","message":{"role":"user","content":body}})).unwrap()
    };
    let first = message("first line");
    writeln!(file, "{first}").unwrap();
    write!(file, "{}", message("unfinished")).unwrap();
    let read = |input: &CaptureWorkerTurns| {
        let sample = core.sample(input).unwrap();
        assert_eq!(
            sample.observation.native_source_status.as_deref(),
            Some("available")
        );
        core.writers.evidence.sources().unwrap()
    };
    let rows = read(&input);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], format!("native:{id}:{}:0", path.display()));
    assert_eq!(read(&input), rows);
    writeln!(file).unwrap();
    input.turn_number = 2;
    let rows = read(&input);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(
        rows[1]["id"],
        format!("native:{id}:{}:{}", path.display(), first.len() + 1)
    );
    assert_eq!(read(&input), rows);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_preview_fast_path_still_reads_observed_model() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(dir.path());
    let core = reg.sessions().unwrap();
    let mut row = retained(dir.path());
    row["provider"] = "antigravity".into();
    let id = text(&row["id"]).to_owned();
    let cwd = text(&row["cwd"]).to_owned();
    let session = core.registry().insert(row, false).unwrap();

    let transcript = dir.path().join("agy-transcript.jsonl");
    std::fs::write(
        &transcript,
        "{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\"created_at\":\"2026-12-18T17:00:00Z\"}\n",
    )
    .unwrap();
    let bindings = dir.path().join("threads/antigravity-conversations");
    std::fs::create_dir_all(&bindings).unwrap();
    std::fs::write(
        bindings.join(format!("{id}.json")),
        json!({
            "sessionId": id,
            "nativeSessionId": "conv-agy-preview",
            "transcriptPath": transcript.to_string_lossy(),
            "cwd": cwd,
            "observedAt": "2026-12-18T17:00:00Z"
        })
        .to_string(),
    )
    .unwrap();

    let (epoch, revision) = {
        let r = session.lock();
        (r.epoch, r.revision)
    };
    core.refresh_preview(
        &session,
        epoch,
        revision,
        vec![json!({"text": "Completed the task."})],
        None,
    )
    .await
    .unwrap();

    let observed = session.lock().record["observedModel"].clone();
    assert_eq!(observed["model"], "gemini-4-neon-xhigh");
    assert_eq!(observed["effort"], "xhigh");
    assert_eq!(
        session.lock().record["latestPreview"],
        "Completed the task."
    );
    session.lock().record["executionState"] = "completed".into();
    core.shutdown().await.unwrap();
}
