//! File publication and post-commit visibility checks. These use private
//! directories and real filesystem operations, with no broker or provider.
use cyberdeck_broker::{
    jsjson,
    store::strigoi::{Environment, StrigoiStore},
};
use serde_json::json;
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

const ACTOR: &str = "10000000-0000-4000-8000-000000000001";
const RESIDENT: &str = "orchestration/strigoi";

#[test]
fn quarantine_failure_never_repairs_or_replaces_the_original() {
    struct Predictable;
    impl Environment for Predictable {
        fn uuid(&self) -> String {
            ACTOR.into()
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(RESIDENT);
    let log = dir.join("records.jsonl");
    let quarantine = dir.join(format!("records.jsonl.tail-{ACTOR}"));
    // Rename of the evidence file over a directory must fail. This also works
    // under privileges that bypass a read-only mode on the parent directory.
    fs::create_dir_all(&quarantine).unwrap();
    let tail = [b'{', 0x80, 0xff];
    fs::write(&log, tail).unwrap();
    let store = StrigoiStore::with_environment(tmp.path(), Arc::new(Predictable))
        .on_pins_changed(|| panic!("refused mutation must not publish pins"));
    let mut next = store.read().unwrap();
    next["retainedSessionIds"] = json!([ACTOR]);
    next["revision"] = 1.into();
    let err = store.compare_and_swap(0, "test", &next).unwrap_err();
    assert_eq!(err.code(), "STRIGOI_IO_ERROR");
    assert_eq!(err.to_string(), "Resident journal write or sync failed");
    assert_eq!(fs::read(&log).unwrap(), tail);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
    assert_eq!(store.read().unwrap()["revision"], 0);
}

#[test]
fn catalog_invalidations_follow_visible_pins_and_archive_head_confirmation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let counter = Arc::new(AtomicUsize::new(0));
    let watch = counter.clone();
    let reader = StrigoiStore::new(root);
    let dir = root.join(RESIDENT);
    let store = StrigoiStore::new(root).on_pins_changed(move || {
        match watch.fetch_add(1, Ordering::SeqCst) {
            0 => assert!(reader.pins().unwrap().contains(ACTOR)),
            1 => {
                let safety = reader.evidence_safety().unwrap();
                assert_eq!(safety["retainedSessionIds"], json!([ACTOR]));
                assert_eq!(
                    fs::read(dir.join("evidence-safety.json.initialized")).unwrap(),
                    b"1\n"
                );
            }
            n => {
                let head = fs::read_to_string(dir.join("sources.jsonl.head")).unwrap();
                assert_eq!(jsjson::parse(&head).unwrap()["count"], n - 1);
                assert_eq!(reader.sources().unwrap().len(), n - 1);
            }
        }
    });
    let mut next = store.read().unwrap();
    next["revision"] = 1.into();
    next["retainedSessionIds"] = json!([ACTOR]);
    store.compare_and_swap(0, "pin", &next).unwrap();
    assert!(store.compare_and_swap(0, "stale", &next).is_err());
    let event = json!({"id":ACTOR,"cursor":1,"sessionId":ACTOR,
        "occurredAt":"2026-12-15T00:00:00.123Z","kind":"prompt",
        "source":"human","text":"original","data":{}});
    store.record_event(&event, None).unwrap();
    let first = store.archived_turn_events(ACTOR).unwrap();
    assert_eq!(first, vec![event]);
    assert_eq!(counter.load(Ordering::SeqCst), 3);

    // Reproduce a visible append beyond a previous durable head. A different
    // store instance appends, and its head publication is lost before retry.
    let path = root.join(RESIDENT).join("sources.jsonl.head");
    let old = fs::read(&path).unwrap();
    StrigoiStore::new(root)
        .capture("artifact", "second", &json!("another"), &[ACTOR.into()])
        .unwrap();
    fs::write(&path, old).unwrap();
    assert_eq!(store.sources().unwrap().len(), 2);
    assert_eq!(counter.load(Ordering::SeqCst), 3);
    store.confirm_archive().unwrap();
    store.confirm_archive().unwrap();
    assert_eq!(counter.load(Ordering::SeqCst), 4);
}

#[test]
fn isolated_archive_corruption_persists_a_hold_before_ordinary_reference_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = StrigoiStore::new(root);
    let mut next = store.read().unwrap();
    next["revision"] = 1.into();
    next["retainedSessionIds"] = json!([ACTOR]);
    store.compare_and_swap(0, "pin", &next).unwrap();
    fs::write(root.join(RESIDENT).join("sources.json.initialized"), "2\n").unwrap();
    store
        .with_references(&[ACTOR.into()], None, || {
            let reader = StrigoiStore::new(root);
            assert!(reader.held());
            assert_eq!(
                reader.read()?["hold"]["code"],
                "continuity-evidence-unavailable"
            );
            assert_eq!(
                reader.evidence_safety()?["retainedSessionIds"],
                json!([ACTOR])
            );
            Ok(())
        })
        .unwrap();
    let result =
        store.delete_session::<()>(ACTOR, None, || panic!("held evidence cannot be deleted"));
    assert_eq!(
        result.unwrap_err().to_string(),
        "STRIGOI_EVIDENCE_REFERENCED"
    );
}

fn seed_active(root: &std::path::Path) {
    let fixture = jsjson::parse(include_str!("oracles/p2-strigoi/agent.json")).unwrap();
    for (name, row) in fixture["before"].as_object().unwrap() {
        let path = root.join(name);
        if let Some(text) = row["body"].as_str() {
            fs::write(&path, text).unwrap();
        } else {
            fs::create_dir_all(&path).unwrap();
        }
    }
}

#[test]
fn checkpoint_lost_reply_retries_once_across_drivers_and_restart() {
    use cyberdeck_broker::methods::strigoi::{Control, Offline};
    use std::sync::Barrier;
    const METHOD: &str = "agent.strigoi.checkpoint";
    #[derive(Default)]
    struct Count(AtomicUsize);
    impl Environment for Count {
        fn capture_native(
            &self,
            _: &StrigoiStore,
            _: &serde_json::Value,
        ) -> cyberdeck_broker::store::Result<()> {
            self.0.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(30));
            Ok(())
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed_active(root);
    let env = Arc::new(Count::default());
    let open = || Control::new(root, env.clone(), Arc::new(Offline));
    let request = json!({"actorSessionId":ACTOR, "prose":"first", "mutationId":"ambiguous"});
    let start = Barrier::new(4);
    let replies = std::thread::scope(|scope| {
        (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let control = open();
                    start.wait();
                    control.execute(METHOD, &request).unwrap()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(replies.iter().all(|r| r == &replies[0]));
    assert_eq!(env.0.load(Ordering::Relaxed), 1);
    let mut later = request.clone();
    later["mutationId"] = "later".into();
    let latest = open().execute(METHOD, &later).unwrap();
    // Drop every store. Make fresh evidence capture impossible, as a caller
    // who lost the reply must be able to recover the original receipt alone.
    fs::write(root.join("orchestration/instructions.jsonl"), b"{bad}\n").unwrap();
    let control = open();
    assert_eq!(control.execute(METHOD, &request).unwrap(), replies[0]);
    let mut conflict = request.clone();
    conflict["prose"] = "different".into();
    assert_eq!(
        control.execute(METHOD, &conflict).unwrap_err().code,
        "STRIGOI_MUTATION_CONFLICT"
    );
    conflict["mutationId"] = "initial".into();
    assert_eq!(
        control.execute(METHOD, &conflict).unwrap_err().code,
        "STRIGOI_MUTATION_CONFLICT"
    );
    assert_eq!(env.0.load(Ordering::Relaxed), 2);
    let state = StrigoiStore::new(root).read().unwrap();
    assert_eq!(state["revision"], 3);
    assert_eq!(state["latestPacket"], latest);
    assert_eq!(state["continuityReceipts"].as_array().unwrap().len(), 2);
}

#[test]
fn checkpoint_cuts_busy_catalog_and_transcript_then_sees_the_next_suffix() {
    use cyberdeck_broker::methods::strigoi::{Control, Offline};
    use std::{
        io::Write,
        sync::{Barrier, atomic::AtomicBool},
        time::Duration,
    };
    struct Capture(AtomicBool);
    impl Environment for Capture {
        fn capture_native(
            &self,
            _: &StrigoiStore,
            _: &serde_json::Value,
        ) -> cyberdeck_broker::store::Result<()> {
            self.0.store(true, Ordering::Release);
            Ok(())
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed_active(root);
    let env = Arc::new(Capture(AtomicBool::new(false)));
    let control = Control::new(root, env.clone(), Arc::new(Offline));
    // Prime the isolated registry's actor view. Production has in-memory
    // runtime records, independent of the evidence readers being raced here.
    let current = control.execute("strigoi.inspect", &json!({})).unwrap();
    assert_eq!(current["runtime"]["id"], ACTOR);
    let catalog = root.join("sessions/catalog.jsonl");
    let row = fs::read(&catalog).unwrap();
    fs::write(&catalog, row.repeat(256)).unwrap();
    let transcript = root.join("threads/semantic-transcript.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let event = |id, cursor| {
        format!(
            "{}\n",
            json!({
                "id":id,"sessionId":ACTOR,"cursor":cursor,"kind":"prompt",
                "source":"human","text":"retain","data":{},"occurredAt":"2026-12-15T00:00:00.123Z"
            })
        )
    };
    fs::write(&transcript, event(ACTOR, 1)).unwrap();
    let start = Barrier::new(2);
    let request = |id| json!({"actorSessionId":ACTOR,"prose":"busy","mutationId":id});
    let checkpoint = |id| control.execute("agent.strigoi.checkpoint", &request(id));
    let saved = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut catalog = fs::OpenOptions::new().append(true).open(&catalog).unwrap();
            let mut threads = fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            start.wait();
            let mut writes = 0;
            while !env.0.load(Ordering::Acquire) && writes < 1000 {
                catalog.write_all(&row).unwrap();
                threads.write_all(b"\n").unwrap();
                writes += 1;
                std::thread::sleep(Duration::from_millis(4));
            }
            writes
        });
        start.wait();
        let saved = checkpoint("cut");
        env.0.store(true, Ordering::Release);
        assert!(writer.join().unwrap() >= 2);
        saved.unwrap()
    });
    let store = StrigoiStore::new(root);
    let mut count = 0;
    store
        .visit_packet(&saved, |_, rows| {
            count += rows.as_array().unwrap().len();
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 2);
    let next = event("10000000-0000-4000-8000-000000000002", 2);
    fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap()
        .write_all(next.as_bytes())
        .unwrap();
    let latest = checkpoint("next").unwrap();
    assert_ne!(saved, latest);
    assert_eq!(store.archived_turn_events(ACTOR).unwrap().len(), 2);
    assert_eq!(checkpoint("cut").unwrap(), saved);
    let state = store.read().unwrap();
    assert_eq!(state["latestPacket"], latest);
    assert_eq!(state["revision"], 3);
}

#[test]
fn malformed_committed_evidence_never_publishes_a_checkpoint() {
    use cyberdeck_broker::methods::strigoi::{Control, Offline};
    use std::io::Write;
    for path in [
        "sessions/catalog.jsonl",
        "threads/semantic-transcript.jsonl",
        "orchestration/instructions.jsonl",
        "orchestration/worker-coordination-v1.jsonl",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        seed_active(root);
        let control = Control::new(
            root,
            Arc::new(cyberdeck_broker::store::strigoi::System),
            Arc::new(Offline),
        );
        let checkpoint = |id| {
            control.execute(
                "agent.strigoi.checkpoint",
                &json!({"actorSessionId":ACTOR,"prose":"strict","mutationId":id}),
            )
        };
        let original = checkpoint("accepted").unwrap();
        let source = root.join(path);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&source)
            .unwrap()
            .write_all(b"{malformed}\n")
            .unwrap();
        for _ in 0..2 {
            let error = checkpoint("bad").unwrap_err();
            assert_ne!(error.code, "STRIGOI_MUTATION_CONFLICT");
            let state = StrigoiStore::new(root).read().unwrap();
            assert_eq!(state["latestPacket"], original);
            assert_eq!(state["revision"], 2);
        }
    }
}

#[test]
fn revoked_grant_after_capture_cannot_publish_checkpoint_receipt() {
    use cyberdeck_broker::methods::strigoi::{Control, Offline};
    struct Revoke;
    impl Environment for Revoke {
        fn capture_native(
            &self,
            store: &StrigoiStore,
            _: &serde_json::Value,
        ) -> cyberdeck_broker::store::Result<()> {
            let mut state = store.read()?;
            state["revision"] = 2.into();
            state["activeBinding"]["grant"]["capabilities"] = json!(["thread.read"]);
            store.compare_and_swap(1, "revoke", &state)?;
            Ok(())
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed_active(root);
    let control = Control::new(root, Arc::new(Revoke), Arc::new(Offline));
    let err = control
        .execute(
            "agent.strigoi.checkpoint",
            &json!({
                "actorSessionId":ACTOR, "prose":"prepared", "mutationId":"cannot-publish"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "CAPABILITY_DENIED");
    let store = StrigoiStore::new(root);
    let state = store.read().unwrap();
    assert_eq!(state["revision"], 2);
    assert!(state.get("latestPacket").is_none());
    assert!(state.get("continuityReceipts").is_none());
    assert!(!store.sources().unwrap().is_empty());
}

#[test]
fn deep_event_extensions_survive_capture_observation_and_adoption_view() {
    use cyberdeck_broker::store::strigoi::Turn;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed_active(root);
    let store = StrigoiStore::new(root);
    fs::create_dir(root.join("threads")).unwrap();
    let deep = format!("{}null{}", "[".repeat(8192), "]".repeat(8192));
    let mut event = jsjson::Document(json!({
        "id":ACTOR,"cursor":1,"sessionId":ACTOR,"occurredAt":"2026-12-15T00:00:00.123Z",
        "kind":"prompt","source":"human","text":"retain","data":{}
    }));
    event["data"]["extension"] = jsjson::parse(&deep).unwrap();
    let line = format!("{}\n", jsjson::stringify(&event).unwrap());
    fs::write(root.join("threads/semantic-transcript.jsonl"), line).unwrap();
    let sources = store.capture_sources(None).unwrap();
    let who = json!({"sessionId":ACTOR,"generation":3,"incarnation":1});
    let reference = store.write_packet(&who, "intent", &sources).unwrap();
    assert_eq!(
        store.observe_turn("missing", &who).unwrap(),
        json!({"outcome":"unknown"})
    );
    let prompt = store
        .turn_prompt(Turn::Adoption, &who, Some(&reference), None)
        .unwrap();
    assert!(prompt.contains(&deep));
}
