//! Cut the power at every write and handover boundary in turn. Whatever the
//! moment, retrying ends in the same history with each message typed once.
use super::*;

/// One agent-visible step. Agents retry a failed call with the same ID.
type Step = fn(&World, &str) -> MethodResult;

fn script() -> Vec<Step> {
    vec![
        |w, id| w.post(B, id, "1", json!({"act":"propose","text":"One"})),
        |w, id| w.post(A, id, "1", json!({"act":"object","revision":1,"text":"No"})),
        |w, id| w.post(B, id, "2", json!({"act":"ask","text":"Why?"})),
        |w, id| w.post(A, id, "2", json!({"act":"answer","ask":3,"text":"Cost"})),
        |w, id| w.post(B, id, "3", json!({"act":"propose","text":"Two"})),
        |w, id| w.post(A, id, "3", json!({"act":"accept","revision":2})),
    ]
}

fn dead(w: &World) -> bool {
    w.service.store.lock().crash_in == Some(0)
}

/// Runs the whole conversation, dying once at boundary `n`.
/// Returns the history, what was typed, and whether the crash happened.
fn run(n: u32) -> (Vec<String>, Vec<(String, String)>, bool) {
    let mut w = World::new();
    w.service.store.lock().crash_in = Some(n);
    let mut crashed = false;
    let mut attempt = |w: &mut World, step: &dyn Fn(&World) -> MethodResult| loop {
        let result = step(w);
        let accepted = result.is_ok();
        if accepted {
            w.settle();
        }
        if !dead(w) {
            return result.unwrap();
        }
        assert!(!crashed, "died twice");
        crashed = true;
        w.restart();
        if accepted {
            // The caller heard yes, so it will not retry. Recovery must finish.
            w.settle();
            return result.unwrap();
        }
    };
    let opened = attempt(&mut w, &|w| {
        w.call("open", &json!({"actorSessionId":A,"requestId":"r","to":[B],"subject":"s","text":"Start","closesWhen":"agreed"}))
    });
    let id = str(&opened["matterId"]).to_owned();
    for step in script() {
        attempt(&mut w, &|w| step(w, &id));
    }
    w.settle();
    assert!(
        w.service.store.lock().live().unwrap().is_empty(),
        "crash at {n} left work behind"
    );
    let history = w
        .service
        .thread(&id)
        .unwrap()
        .matter
        .log()
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect();
    let typed = w
        .terminals
        .typed
        .lock()
        .iter()
        .map(|(to, _, m)| (to.clone(), m.replace(&id, "ID")))
        .collect();
    (history, typed, crashed)
}

#[test]
fn a_crash_at_any_boundary_changes_nothing_that_anyone_can_see() {
    let (history, typed, crashed) = run(u32::MAX);
    assert!(!crashed);
    assert!(
        history
            .last()
            .unwrap()
            .contains(r#""outcome":"agreed","revision":2"#)
    );
    let unique: HashSet<_> = typed.iter().collect();
    assert_eq!(unique.len(), typed.len());
    // Each boundary is its own world, so they can die side by side.
    let (next, points) = (AtomicU64::new(0), AtomicU64::new(0));
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                loop {
                    let n = next.fetch_add(1, Ordering::Relaxed) as u32;
                    let (h, t, crashed) = run(n);
                    if !crashed {
                        break;
                    }
                    points.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(h, history, "history differs after a crash at boundary {n}");
                    assert_eq!(t, typed, "messages differ after a crash at boundary {n}");
                }
            });
        }
    });
    let points = points.into_inner();
    println!("{points} crash points");
    assert!(points > 40, "only {points} boundaries were exercised");
}
