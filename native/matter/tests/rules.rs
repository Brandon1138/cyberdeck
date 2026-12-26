//! The rules, checked two ways: every reachable state of small matters, and
//! long random sequences. Both compare against `oracle`, which rereads the raw
//! log from scratch and shares no code with the implementation.
use cyberdeck_matter::*;
use proptest::prelude::*;
use std::collections::{BTreeSet, HashSet};

const DEADLINE: u64 = 1_000;

fn text(s: &str) -> Text {
    Text::new(s).unwrap()
}
fn id(n: usize) -> ActId {
    ActId::new(format!("act-{n}")).unwrap()
}
fn charter(rule: Rule, seats: usize, max_acts: u32) -> Charter {
    let seats = (0..seats)
        .map(|n| Party::new(format!("orchestrator:{n}")).unwrap())
        .collect();
    Charter::new(
        Subject::new("Who owns the parser").unwrap(),
        rule,
        seats,
        max_acts,
        Millis(DEADLINE),
    )
    .unwrap()
}
fn open(charter: Charter) -> Matter {
    Matter::replay([Matter::open(charter, text("Please look"), Millis(0)).unwrap()]).unwrap()
}
fn commit(matter: &Matter, events: Vec<Event>) -> Matter {
    Matter::replay(matter.log().iter().cloned().chain(events)).unwrap()
}
fn act(matter: &Matter, n: usize, by: u8, body: Act, at: u64) -> Result<Matter, Refusal> {
    match matter.act(id(n), Seat(by), body, Millis(at))? {
        Decision::Commit(events) => Ok(commit(matter, events)),
        Decision::Recorded(_) => Ok(matter.clone()),
    }
}
fn accept(revision: u32) -> Act {
    Act::Position {
        revision: Revision(revision),
        position: Stance::Accept,
    }
}
fn object(revision: u32) -> Act {
    Act::Position {
        revision: Revision(revision),
        position: Stance::Object {
            reason: text("It breaks replay"),
        },
    }
}
fn abstain(revision: u32) -> Act {
    Act::Position {
        revision: Revision(revision),
        position: Stance::Abstain {
            reason: text("Not my area"),
        },
    }
}
fn propose(s: &str) -> Act {
    Act::Propose { text: text(s) }
}
fn answer(ask: u32) -> Act {
    Act::Answer {
        ask: Seq(ask),
        text: text("Done"),
    }
}
fn ask(to: &[u8]) -> Act {
    Act::Ask {
        to: to.iter().copied().map(Seat).collect(),
        text: text("Which branch?"),
    }
}

/// What the log means, by direct reading. Returns the only outcome kind the
/// acts so far allow, or None while the matter should still be open.
fn oracle(events: &[Event]) -> Option<&'static str> {
    let Event::Opened { charter, .. } = &events[0] else {
        panic!("not opened")
    };
    let seats = charter.seats().count();
    let acts: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(n, e)| match e {
            Event::Acted { by, body, .. } => Some((n, *by, body)),
            _ => None,
        })
        .collect();
    let vacant: HashSet<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Vacated { seat, .. } => Some(*seat),
            _ => None,
        })
        .collect();
    if acts
        .iter()
        .any(|(_, _, b)| matches!(b, Act::Withdraw { .. }))
    {
        return Some("withdrawn");
    }
    // The last proposal, and each seat's last word after it.
    let last = acts
        .iter()
        .rposition(|(_, _, b)| matches!(b, Act::Propose { .. }));
    let word = |seat: Seat| {
        let from = last?;
        acts[from..]
            .iter()
            .rev()
            .find_map(|(_, by, body)| match body {
                Act::Position { position, .. } if *by == seat => Some(match position {
                    Stance::Accept => "accept",
                    Stance::Object { .. } => "object",
                    Stance::Abstain { .. } => "abstain",
                }),
                Act::Propose { .. } if *by == seat => Some("accept"),
                _ => None,
            })
    };
    let words: Vec<_> = (0..seats as u8).filter_map(|s| word(Seat(s))).collect();
    let stuck = if words.iter().any(|w| *w != "accept") {
        "split"
    } else {
        "lapsed"
    };
    match charter.rule() {
        Rule::Agreement => {
            if !vacant.is_empty() {
                return Some(stuck);
            }
            let accepts = words.iter().filter(|w| **w == "accept").count();
            if words.len() == seats && !words.contains(&"object") && accepts >= 2 {
                return Some("agreed");
            }
        }
        Rule::Acknowledge => {
            if vacant.contains(&Seat(0)) {
                return Some("lapsed");
            }
            let mut asks: Vec<(usize, Seat)> = (1..seats as u8).map(|s| (0, Seat(s))).collect();
            for (n, _, body) in &acts {
                if let Act::Ask { to, .. } = body {
                    asks.extend(to.iter().map(|s| (*n, *s)));
                }
            }
            let answered = |n: usize, seat: Seat| {
                acts.iter().any(|(_, by, b)| {
                    *by == seat && matches!(b, Act::Answer { ask, .. } if ask.0 as usize == n)
                })
            };
            let mut lost = false;
            if asks.iter().all(|(n, seat)| {
                let done = answered(*n, *seat);
                lost |= !done && vacant.contains(seat);
                done || vacant.contains(seat)
            }) {
                return Some(if lost { "lapsed" } else { "acknowledged" });
            }
        }
    }
    (acts.len() as u32 + 1 >= charter.max_acts()).then_some(stuck)
}
fn kind(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Acknowledged => "acknowledged",
        Outcome::Agreed { .. } => "agreed",
        Outcome::Split { .. } => "split",
        Outcome::Lapsed { .. } => "lapsed",
        Outcome::Withdrawn { .. } => "withdrawn",
    }
}

/// Whether the rules let this seat do this now, again by direct reading.
fn permitted(events: &[Event], by: u8, body: &Act, now: u64) -> bool {
    let Event::Opened { charter, .. } = &events[0] else {
        panic!("not opened")
    };
    let seats = charter.seats().count() as u8;
    let present = |seat: u8| {
        seat < seats
            && !events
                .iter()
                .any(|e| matches!(e, Event::Vacated { seat: s, .. } if s.0 == seat))
    };
    if events.iter().any(|e| matches!(e, Event::Closed { .. })) || now >= DEADLINE || !present(by) {
        return false;
    }
    let mine = |test: &dyn Fn(&Act) -> bool| {
        events
            .iter()
            .any(|e| matches!(e, Event::Acted { by: b, body, .. } if b.0 == by && test(body)))
    };
    let agreement = charter.rule() == Rule::Agreement;
    match body {
        Act::Say { .. } => true,
        Act::Ask { to, .. } => !to.is_empty() && to.iter().all(|s| s.0 != by && present(s.0)),
        Act::Answer { ask, .. } => {
            let addressed = match events.get(ask.0 as usize) {
                Some(Event::Opened { .. }) => {
                    let engaged =
                        mine(&|b| matches!(b, Act::Propose { .. } | Act::Position { .. }));
                    by != 0 && !engaged
                }
                Some(Event::Acted {
                    body: Act::Ask { to, .. },
                    ..
                }) => to.iter().any(|s| s.0 == by),
                _ => false,
            };
            addressed && !mine(&|b| matches!(b, Act::Answer { ask: a, .. } if a == ask))
        }
        Act::Propose { .. } => agreement,
        Act::Position { revision, .. } => {
            let proposals = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        Event::Acted {
                            body: Act::Propose { .. },
                            ..
                        }
                    )
                })
                .count();
            agreement && proposals > 0 && revision.0 as usize == proposals
        }
        Act::Withdraw { .. } => by == 0,
    }
}

/// Holds in every state, however it was reached.
fn invariants(matter: &Matter, now: u64) {
    let log = matter.log();
    let closes = log
        .iter()
        .filter(|e| matches!(e, Event::Closed { .. }))
        .count();
    assert_eq!(
        closes,
        usize::from(!matter.is_open()),
        "one outcome or none"
    );
    if !log.iter().any(|e| {
        matches!(e, Event::Closed { outcome, .. }
            if matches!(outcome, Outcome::Split { cause: Cause::Deadline, .. }
                | Outcome::Lapsed { cause: Cause::Deadline, .. }))
    }) {
        assert_eq!(matter.outcome().map(kind), oracle(log), "{log:#?}");
    }
    if matter.is_open() {
        assert!(!matter.owed().is_empty(), "nobody is expected to act");
        for (seat, _, _) in matter.owed() {
            assert!(!matter.is_vacant(seat), "a lost seat cannot owe anything");
        }
        let owed: HashSet<_> = matter.owed().into_iter().map(|(s, o, _)| (s, o)).collect();
        for (seq, ask) in matter.asks() {
            for (seat, reply) in &ask.replies {
                assert_eq!(
                    *reply == Reply::Owed,
                    owed.contains(&(*seat, Owed::Reply { ask: *seq })),
                    "an unanswered ask must stay owed"
                );
            }
        }
        let closed = commit(matter, matter.expire(Millis(DEADLINE)));
        assert!(!closed.is_open(), "the deadline always closes it");
    }
    if let Some(Outcome::Split { spread, .. }) = matter.outcome() {
        assert_eq!(spread.len(), matter.charter().seats().count());
    }
    // Delivery keys identify one wake each, for seats that can still receive it.
    let signals = matter.signals(Millis(now));
    let keys: HashSet<_> = signals.iter().map(|(s, k)| (*s, k.to_string())).collect();
    assert_eq!(keys.len(), signals.len());
    assert!(signals.iter().all(|(s, _)| !matter.is_vacant(*s)));
    if !matter.is_open() {
        // Each surviving seat hears the end, except the one whose act was the end.
        let told: BTreeSet<_> = signals
            .iter()
            .filter(|(_, k)| {
                matches!(
                    k,
                    Signal::Outcome | Signal::Settled | Signal::Owed(Owed::Settle)
                )
            })
            .map(|(s, _)| *s)
            .collect();
        let missing = matter
            .charter()
            .seats()
            .filter(|(s, _)| !matter.is_vacant(*s) && !told.contains(s))
            .count();
        assert!(missing <= 1, "{missing} seats never hear the outcome");
    }
    // Disk is the same state.
    let body = serde_json::to_string(log).unwrap();
    let back: Vec<Event> = serde_json::from_str(&body).unwrap();
    assert_eq!(&Matter::replay(back).unwrap(), matter);
}

fn moves(matter: &Matter) -> Vec<(u8, Act)> {
    let seats = matter.charter().seats().count() as u8;
    let revision = matter.proposal().map_or(1, |p| p.revision.0);
    let mut moves = vec![];
    for by in 0..seats {
        moves.push((by, Act::Say { text: text("fyi") }));
        moves.push((by, ask(&[(by + 1) % seats])));
        moves.push((by, propose("plan")));
        moves.push((by, accept(revision)));
        moves.push((by, object(revision)));
        moves.push((by, abstain(revision)));
        moves.push((
            by,
            Act::Withdraw {
                reason: text("moot"),
            },
        ));
        for seq in matter.asks().keys() {
            moves.push((by, answer(seq.0)));
        }
    }
    moves
}

/// Acts that are mostly forbidden: wrong seat, wrong text, wrong question.
fn intrusions(matter: &Matter) -> Vec<(u8, Act)> {
    let seats = matter.charter().seats().count() as u8;
    let revision = matter.proposal().map_or(1, |p| p.revision.0);
    let mut acts: Vec<_> = moves(matter)
        .into_iter()
        .filter(|(by, _)| *by == 0)
        .map(|(_, body)| (seats, body))
        .collect();
    for by in 0..seats {
        acts.extend([
            (by, accept(revision + 1)),
            (by, accept(revision - 1)),
            (by, ask(&[])),
            (by, ask(&[by])),
            (by, ask(&[(by + 1) % seats, seats])),
        ]);
        acts.extend((0..=matter.log().len() as u32).map(|seq| (by, answer(seq))));
    }
    acts
}

/// Checks one state and returns every state that can follow it.
fn step_from(matter: &Matter, depth: usize) -> Vec<Matter> {
    invariants(matter, depth as u64);
    if !matter.is_open() {
        for (by, body) in moves(matter) {
            assert_eq!(act(matter, depth, by, body, 1), Err(Refusal::Closed));
        }
        return vec![];
    }
    let mut next_states = vec![];
    for (by, body) in moves(matter).into_iter().chain(intrusions(matter)) {
        for now in [depth as u64, DEADLINE - 1, DEADLINE] {
            assert_eq!(
                matter
                    .act(id(depth), Seat(by), body.clone(), Millis(now))
                    .is_ok(),
                permitted(matter.log(), by, &body, now),
                "seat {by} at {now}: {body:?} after {:#?}",
                matter.log()
            );
        }
    }
    for (by, body) in moves(matter) {
        if let Ok(next) = act(matter, depth, by, body.clone(), depth as u64) {
            // Retrying is free, and the same ID cannot carry other words.
            assert!(matches!(
                next.act(id(depth), Seat(by), body, Millis(5_000)),
                Ok(Decision::Recorded(_))
            ));
            assert_eq!(
                next.act(
                    id(depth),
                    Seat(by),
                    Act::Say {
                        text: text("other")
                    },
                    Millis(1)
                ),
                Err(Refusal::ActIdReused)
            );
            next_states.push(next);
        }
    }
    for seat in 0..matter.charter().seats().count() as u8 {
        let events = matter.vacate(Seat(seat), Millis(depth as u64));
        if !events.is_empty() {
            next_states.push(commit(matter, events));
        }
    }
    next_states
}
fn explore(matter: &Matter, depth: usize) -> usize {
    let next = step_from(matter, depth);
    1 + next.iter().map(|m| explore(m, depth + 1)).sum::<usize>()
}

#[test]
fn every_reachable_state_of_a_small_matter_keeps_the_invariants() {
    for (rule, seats, acts, at_least) in [
        (Rule::Agreement, 2, 5, 5_000),
        (Rule::Acknowledge, 2, 6, 1_000),
        (Rule::Agreement, 3, 4, 2_000),
        (Rule::Acknowledge, 3, 5, 1_000),
    ] {
        let first = step_from(&open(charter(rule, seats, acts)), 1);
        let count = 1 + std::thread::scope(|scope| {
            let branches: Vec<_> = first
                .iter()
                .map(|m| scope.spawn(move || explore(m, 2)))
                .collect();
            branches
                .into_iter()
                .map(|branch| branch.join().unwrap())
                .sum::<usize>()
        });
        println!("{rule:?} seats={seats} acts={acts}: {count} states");
        assert!(count > at_least, "explored only {count} states");
    }
}

#[derive(Debug, Clone)]
enum Step {
    Act(u8, usize),
    Stale(u8),
    Vacate(u8),
    Expire,
    Settle(u8),
    Retry(usize),
}
fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        20 => (0..4u8, any::<prop::sample::Index>()).prop_map(|(s, i)| Step::Act(s, i.index(1000))),
        2 => (0..4u8).prop_map(Step::Stale),
        1 => (0..4u8).prop_map(Step::Vacate),
        1 => Just(Step::Expire),
        1 => (0..4u8).prop_map(Step::Settle),
        3 => (0..40usize).prop_map(Step::Retry),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 600, failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn long_random_matters_keep_the_invariants(
        agreement in any::<bool>(), seats in 2..5usize, max in 2..30u32,
        gaps in prop::collection::vec(0..60u64, 40), steps in prop::collection::vec(step(), 1..40),
    ) {
        let rule = if agreement { Rule::Agreement } else { Rule::Acknowledge };
        let mut matter = open(charter(rule, seats, max));
        let (mut now, mut done) = (0, vec![]);
        for (n, step) in steps.into_iter().enumerate() {
            now += gaps[n];
            let before = matter.log().len();
            match step {
                Step::Act(by, pick) => {
                    let options: Vec<_> = moves(&matter).into_iter().filter(|(s, _)| *s == by).collect();
                    if let Some((by, body)) = options.get(pick % options.len().max(1)).cloned() {
                        let allowed = permitted(matter.log(), by, &body, now);
                        let result = act(&matter, n, by, body.clone(), now);
                        prop_assert_eq!(result.is_ok(), allowed);
                        match result {
                            Ok(next) => { matter = next; done.push((n, by, body)); }
                            Err(refusal) => prop_assert!(refusal.code().starts_with("MATTER_")),
                        }
                    }
                }
                Step::Stale(by) => if let Some(p) = matter.proposal() {
                    // An acceptance of any text but the current one is refused.
                    for wrong in [p.revision.0 - 1, p.revision.0 + 1] {
                        prop_assert!(act(&matter, n, by, accept(wrong), now).is_err());
                    }
                },
                Step::Vacate(seat) => matter = commit(&matter, matter.vacate(Seat(seat), Millis(now))),
                Step::Expire => {
                    let events = matter.expire(Millis(now));
                    prop_assert_eq!(!events.is_empty(), matter.is_open() && now >= DEADLINE);
                    matter = commit(&matter, events);
                }
                Step::Settle(by) => match matter.settle(id(n), Seat(by), text("Ship A"), Millis(now)) {
                    Ok(Decision::Commit(events)) => {
                        let split = matches!(matter.outcome(), Some(Outcome::Split { .. }));
                        prop_assert!(by == 0 && split);
                        matter = commit(&matter, events);
                    }
                    Ok(Decision::Recorded(_)) => prop_assert!(false, "fresh ID was recorded"),
                    Err(_) => {}
                },
                Step::Retry(pick) => if let Some((n, by, body)) = done.get(pick % done.len().max(1)).cloned() {
                    prop_assert!(matches!(matter.act(id(n), Seat(by), body, Millis(now)), Ok(Decision::Recorded(_))));
                },
            }
            prop_assert!(matter.log().len() >= before, "history only grows");
            invariants(&matter, now);
        }
    }

    /// Changing or dropping any stored event is noticed or harmless. It never
    /// yields an outcome the remaining acts do not support.
    #[test]
    fn a_tampered_log_cannot_invent_an_outcome(drop in 0..6usize, stance in 0..3usize) {
        let mut m = open(charter(Rule::Agreement, 2, 20));
        for (n, by, body) in [(1, 1, propose("one")), (2, 0, object(1)), (3, 1, propose("two")), (4, 0, accept(2))] {
            m = act(&m, n, by, body, n as u64).unwrap();
        }
        prop_assert_eq!(m.outcome(), Some(&Outcome::Agreed { revision: Revision(2) }));
        let mut log = m.log().to_vec();
        if let Event::Acted { body, .. } = &mut log[4] {
            *body = [accept(1), object(2), abstain(2)][stance].clone();
        }
        prop_assert!(Matter::replay(log).is_err());
        let mut log = m.log().to_vec();
        if drop < log.len() { log.remove(drop); }
        if let Ok(m) = Matter::replay(log) {
            prop_assert_eq!(m.outcome().map(kind), oracle(m.log()));
        }
    }
}

#[test]
fn a_stored_outcome_must_be_the_one_the_acts_reach() {
    let m = open(charter(Rule::Agreement, 2, 20));
    let m = act(&m, 1, 1, propose("one"), 1).unwrap();
    let agreed = Outcome::Agreed {
        revision: Revision(1),
    };
    let forge = |m: &Matter, outcome: &Outcome, at| {
        let closed = Event::Closed {
            outcome: outcome.clone(),
            at: Millis(at),
        };
        Matter::replay(m.log().iter().cloned().chain([closed]))
    };
    // Nothing closed it, and at the deadline only the true result is accepted.
    assert!(forge(&m, &agreed, 2).is_err());
    assert!(forge(&m, &agreed, DEADLINE).is_err());
    assert!(forge(&m, &Outcome::Acknowledged, DEADLINE).is_err());
    let truth = commit(&m, m.expire(Millis(DEADLINE)));
    assert!(forge(&m, truth.outcome().unwrap(), DEADLINE).is_ok());
}

#[test]
fn a_relayed_message_closes_when_the_recipient_answers() {
    let m = open(charter(Rule::Acknowledge, 2, 10));
    assert_eq!(
        m.signals(Millis(0)),
        [(Seat(1), Signal::Owed(Owed::Reply { ask: Seq(0) }))]
    );
    let m = act(&m, 1, 1, answer(0), 5).unwrap();
    assert_eq!(m.outcome(), Some(&Outcome::Acknowledged));
    // The answerer closed it, so only the sender is told.
    assert_eq!(m.signals(Millis(5)), [(Seat(0), Signal::Outcome)]);
}

#[test]
fn a_pair_agrees_only_on_the_text_both_accepted() {
    let m = open(charter(Rule::Agreement, 2, 20));
    let m = act(&m, 1, 1, propose("Use a queue"), 1).unwrap();
    let m = act(&m, 2, 0, propose("Use a queue with a cap"), 2).unwrap();
    // The first author's acceptance does not carry over to edited text.
    assert!(m.is_open());
    assert_eq!(
        act(&m, 3, 1, accept(1), 3),
        Err(Refusal::StaleRevision {
            current: Revision(2)
        })
    );
    let m = act(&m, 3, 1, accept(2), 3).unwrap();
    assert_eq!(
        m.outcome(),
        Some(&Outcome::Agreed {
            revision: Revision(2)
        })
    );
}

#[test]
fn disagreement_is_recorded_with_each_reason_and_settled_once_by_the_opener() {
    let m = open(charter(Rule::Agreement, 3, 20));
    let m = act(&m, 1, 1, propose("Rewrite it"), 1).unwrap();
    let m = act(&m, 2, 0, object(1), 2).unwrap();
    let m = commit(&m, m.expire(Millis(DEADLINE)));
    let reason = text("It breaks replay");
    assert_eq!(
        m.outcome(),
        Some(&Outcome::Split {
            revision: Revision(1),
            cause: Cause::Deadline,
            spread: vec![
                View::Objected {
                    seat: Seat(0),
                    reason
                },
                View::Accepted { seat: Seat(1) },
                View::Silent { seat: Seat(2) },
            ],
        })
    );
    let decide = |m: &Matter, n, by| m.settle(id(n), Seat(by), text("Keep it"), Millis(1_001));
    assert_eq!(decide(&m, 9, 1), Err(Refusal::OpenerOnly));
    let Ok(Decision::Commit(events)) = decide(&m, 9, 0) else {
        panic!()
    };
    let m = commit(&m, events);
    assert_eq!(m.settlement(), Some(&text("Keep it")));
    assert!(matches!(decide(&m, 9, 0), Ok(Decision::Recorded(_))));
    assert_eq!(decide(&m, 10, 0), Err(Refusal::NotSettleable));
    assert_eq!(
        m.signals(Millis(1_001)),
        [(Seat(1), Signal::Settled), (Seat(2), Signal::Settled)]
    );
}

#[test]
fn a_lost_participant_is_reported_to_whoever_asked() {
    let m = open(charter(Rule::Acknowledge, 3, 20));
    let m = commit(&m, m.vacate(Seat(1), Millis(3)));
    assert!(m.is_open(), "seat 2 can still answer");
    assert!(m.signals(Millis(3)).contains(&(
        Seat(0),
        Signal::Lost {
            ask: Seq(0),
            seat: Seat(1)
        }
    )));
    let m = act(&m, 1, 2, answer(0), 4).unwrap();
    assert_eq!(
        m.outcome(),
        Some(&Outcome::Lapsed {
            cause: Cause::SeatLost,
            spread: vec![]
        })
    );
}

#[test]
fn one_reminder_is_due_halfway_to_the_deadline() {
    let m = open(charter(Rule::Acknowledge, 2, 20));
    let owed = Owed::Reply { ask: Seq(0) };
    assert_eq!(m.signals(Millis(499)).len(), 1);
    assert!(
        m.signals(Millis(500))
            .contains(&(Seat(1), Signal::Reminder(owed)))
    );
}

#[test]
fn a_backwards_clock_cannot_reorder_history() {
    let m = open(charter(Rule::Agreement, 2, 20));
    let m = act(&m, 1, 1, propose("one"), 50).unwrap();
    let m = act(&m, 2, 0, object(1), 10).unwrap();
    assert_eq!(m.log().last().unwrap().at(), Millis(50));
}

#[test]
fn values_reject_what_they_cannot_represent_even_from_disk() {
    assert!(Text::new("  ").is_err());
    assert!(Text::new("x".repeat(Text::MAX_BYTES + 1)).is_err());
    let one = vec![Party::new("a").unwrap()];
    let twice = vec![Party::new("a").unwrap(); 2];
    let make = |seats, acts| {
        Charter::new(
            Subject::new("s").unwrap(),
            Rule::Agreement,
            seats,
            acts,
            Millis(1),
        )
    };
    assert!(make(one, 5).is_err());
    assert!(make(twice, 5).is_err());
    let good = serde_json::to_value(charter(Rule::Agreement, 2, 5)).unwrap();
    for (key, bad) in [
        ("seats", serde_json::json!(["a", "a"])),
        ("maxActs", serde_json::json!(100_000)),
        ("subject", serde_json::json!("")),
        ("extra", serde_json::json!(1)),
    ] {
        let mut value = good.clone();
        value[key] = bad;
        assert!(serde_json::from_value::<Charter>(value).is_err(), "{key}");
    }
}
