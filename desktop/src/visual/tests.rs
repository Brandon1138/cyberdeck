//! Interaction tests on GPUI's headless platform. No window, broker or adapter.
//! `cargo +1.100.0 test --locked --manifest-path desktop/Cargo.toml --features visual-test`
use super::*;
// `use gpui::*` also brings in gpui::test, which would otherwise replace the
// built-in attribute that #[gpui::test] expands to and recurse.
use core::prelude::v1::test;
use std::{cell::Cell, rc::Rc};

const ORC: &str = "11111111-1111-4111-8111-111111111111";
const WORKER: &str = "22222222-2222-4222-8222-222222222222";

fn update(frame: Value) -> Update {
    serde_json::from_value(frame).unwrap()
}
fn fleet(worker: &str) -> Update {
    let session = |id: &str, name: &str, status: &str| {
        json!({"id":id,"name":name,"cwd":env!("CARGO_MANIFEST_DIR"),"provider":"codex",
            "status":status,"generation":1,"presence":"present","active":true})
    };
    let rows = json!([{"key":"/project","label":"project","depth":0},
        {"key":ORC,"depth":1},{"key":WORKER,"depth":2}]);
    update(
        json!({"kind":"fleet","projects":[env!("CARGO_MANIFEST_DIR")],"views":[rows,[],[]],
        "sessions":[session(ORC, "Orc", "Idle"), session(WORKER, "Worker", worker)]}),
    )
}
fn page(epoch: u64, text: &str) -> Update {
    update(
        json!({"kind":"page","id":ORC,"epoch":epoch,"more":false,"events":[{"id":text,
        "kind":"turn","source":"provider","text":text,"time":"2026-01-01T00:00:00Z"}]}),
    )
}
fn empty_page(epoch: u64, more: bool) -> Update {
    Update::Page {
        id: ORC.into(),
        epoch,
        events: vec![],
        more,
    }
}

fn act<R>(
    deck: &Entity<Deck>,
    cx: &mut VisualTestContext,
    f: impl FnOnce(&mut Deck, &mut Window, &mut Context<Deck>) -> R,
) -> R {
    let result = cx.update(|w, app| deck.update(app, |d, cx| f(d, w, cx)));
    cx.run_until_parked();
    result
}
fn select(deck: &Entity<Deck>, cx: &mut VisualTestContext, id: &str) {
    act(deck, cx, |d, w, cx| d.select(Some(id.into()), w, cx));
}
fn write(deck: &Entity<Deck>, cx: &mut VisualTestContext, text: &'static str) {
    act(deck, cx, |d, w, cx| {
        d.draft.update(cx, |d, cx| {
            d.set_value(text, w, cx);
            d.focus(w, cx);
        })
    });
}
fn draft(deck: &Entity<Deck>, cx: &mut VisualTestContext) -> String {
    act(deck, cx, |d, _, cx| d.draft.read(cx).value().to_string())
}

/// The test build consumes commands in memory and never opens a real socket.
fn startup(cx: &mut TestAppContext) -> (Entity<Deck>, &mut VisualTestContext) {
    cx.update(|cx| {
        gpui_component::init(cx);
        menu::init(cx);
    });
    let mut deck = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Deck::new(window, cx));
        deck = Some(view.clone());
        Root::new(view, window, cx)
    });
    let deck = deck.unwrap();
    cx.simulate_resize(size(px(1400.), px(840.)));
    (deck, cx)
}
fn open(cx: &mut TestAppContext) -> (Entity<Deck>, &mut VisualTestContext) {
    let (deck, cx) = startup(cx);
    act(&deck, cx, |d, w, cx| d.receive(fleet("Idle"), w, cx));
    select(&deck, cx, ORC);
    write(&deck, cx, "");
    (deck, cx)
}

fn widths(deck: &Entity<Deck>, cx: &mut VisualTestContext) -> split::Widths {
    act(deck, cx, |d, w, _| {
        let width = f32::from(w.viewport_size().width);
        let widths = d.split.widths(width, d.sidebar, d.wide, d.files);
        assert!(width - widths.left - widths.right >= 305.9, "{widths:?}");
        widths
    })
}
fn at(x: f32) -> Point<Pixels> {
    point(px(x), px(420.))
}
fn hold_divider(cx: &mut VisualTestContext, from: f32, to: f32) {
    cx.simulate_mouse_down(at(from), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(at(to), MouseButton::Left, Modifiers::default());
}
fn release(cx: &mut VisualTestContext, x: f32) {
    cx.simulate_mouse_up(at(x), MouseButton::Left, Modifiers::default());
}

#[gpui::test]
fn layout_shortcuts_keep_the_conversation_and_draft(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    write(&deck, cx, "unsent");
    let epoch = act(&deck, cx, |d, _, _| d.epoch);
    for (step, wide, files) in [(2, true, false), (3, true, true), (1, false, true)] {
        match step {
            1 => cx.dispatch_action(Compact),
            2 => cx.dispatch_action(Wide),
            _ => cx.dispatch_action(ToggleFiles),
        }
        act(&deck, cx, |d, _, _| {
            assert_eq!((d.wide, d.files, d.sidebar), (wide, files, true));
            assert_eq!((d.selected.as_deref(), d.epoch), (Some(ORC), epoch));
        });
        widths(&deck, cx);
        assert_eq!(draft(&deck, cx), "unsent");
    }
    cx.simulate_resize(size(px(860.), px(560.)));
    assert!(widths(&deck, cx).right >= 340.);
}

#[gpui::test]
fn dividers_drag_per_layout_and_reset_on_double_click(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    let preset = widths(&deck, cx).left;
    hold_divider(cx, preset, 420.);
    release(cx, 420.);
    assert!((widths(&deck, cx).left - 420.).abs() < 1.);
    cx.dispatch_action(Wide);
    assert!(
        widths(&deck, cx).left > 600.,
        "wide Fleet has its own width"
    );
    cx.dispatch_action(Compact);
    assert!((widths(&deck, cx).left - 420.).abs() < 1.);
    for click_count in [1, 2] {
        cx.simulate_event(MouseDownEvent {
            position: at(420.),
            click_count,
            ..Default::default()
        });
        release(cx, 420.);
    }
    assert_eq!(widths(&deck, cx).left, preset);
}

#[gpui::test]
fn a_release_outside_the_window_ends_the_drag(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    let start = widths(&deck, cx).left;
    hold_divider(cx, start, 400.);
    assert!(act(&deck, cx, |d, _, _| d.split.dragging.is_some()));
    // The pointer comes back with no button held.
    cx.simulate_mouse_move(at(600.), None, Modifiers::default());
    assert!(act(&deck, cx, |d, _, _| d.split.dragging.is_none()));
    assert!((widths(&deck, cx).left - 400.).abs() < 1.);
}

fn assert_shortcuts_work(deck: &Entity<Deck>, cx: &mut VisualTestContext) {
    act(deck, cx, |d, _, _| d.wide = false);
    cx.dispatch_action(Wide);
    assert!(act(deck, cx, |d, _, _| d.wide), "⌘2 was ignored");
}
#[gpui::test]
fn shortcuts_survive_closing_search(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    cx.dispatch_action(Find);
    cx.dispatch_action(Find);
    assert_shortcuts_work(&deck, cx);
}
#[gpui::test]
fn shortcuts_survive_hiding_fleet_during_a_search(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    cx.dispatch_action(Find);
    cx.dispatch_action(ToggleFleet);
    assert_shortcuts_work(&deck, cx);
}
#[gpui::test]
fn shortcuts_survive_leaving_the_model_field(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    cx.dispatch_action(NewChat);
    act(&deck, cx, |d, w, cx| {
        d.model.update(cx, |m, cx| m.focus(w, cx))
    });
    select(&deck, cx, WORKER);
    assert_shortcuts_work(&deck, cx);
}

#[gpui::test]
fn worker_attention_never_steals_the_conversation(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    write(&deck, cx, "unsent");
    let epoch = act(&deck, cx, |d, _, _| d.epoch);
    act(&deck, cx, |d, w, cx| d.receive(fleet("Needs you"), w, cx));
    act(&deck, cx, |d, _, _| {
        assert_eq!((d.selected.as_deref(), d.epoch), (Some(ORC), epoch));
        assert_eq!(d.sessions[WORKER].status, "Needs you");
    });
    assert_eq!(draft(&deck, cx), "unsent");
    cx.dispatch_action(Next);
    assert_eq!(act(&deck, cx, |d, _, _| d.key()), WORKER);
}

#[gpui::test]
fn drafts_and_late_history_stay_with_their_visit(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    write(&deck, cx, "for the Orc");
    let stale = act(&deck, cx, |d, _, _| d.epoch);
    select(&deck, cx, WORKER);
    assert_eq!(draft(&deck, cx), "");
    write(&deck, cx, "for the worker");
    select(&deck, cx, ORC);
    assert_eq!(draft(&deck, cx), "for the Orc");
    act(&deck, cx, |d, w, cx| {
        let current = d.epoch;
        d.receive(page(stale, "late"), w, cx);
        assert!(d.loading && d.events.is_empty(), "a late page was shown");
        d.receive(page(current, "current"), w, cx);
        assert!(!d.loading);
        assert_eq!(d.events.len(), 1);
        assert_eq!(d.events[0].text, "current");
    });
    select(&deck, cx, WORKER);
    assert_eq!(draft(&deck, cx), "for the worker");
}

#[gpui::test]
fn a_lost_adapter_leaves_only_its_own_send_uncertain(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    write(&deck, cx, "maybe delivered");
    act(&deck, cx, |d, w, cx| {
        d.pending = Some(Pending {
            key: ORC.into(),
            images: vec![],
            body: "maybe delivered".into(),
        });
        let message = "gone".into();
        d.receive(Update::Closed { message }, w, cx);
        assert!(!d.online());
        // Coming back online must not clear the doubt by itself.
        d.reload(w, cx);
        d.receive(fleet("Idle"), w, cx);
    });
    cx.simulate_keystrokes("enter");
    let uncertain = |d: &Deck| d.hold().is_some_and(|h| h.contains("uncertain"));
    act(&deck, cx, |d, _, _| {
        assert!(uncertain(d) && d.pending.is_none());
    });
    assert_eq!(draft(&deck, cx), "maybe delivered");
    select(&deck, cx, WORKER);
    assert_eq!(act(&deck, cx, |d, _, _| d.hold()), None);
    select(&deck, cx, ORC);
    assert!(act(&deck, cx, |d, _, _| uncertain(d)));
    assert_eq!(draft(&deck, cx), "maybe delivered");
}

#[gpui::test]
fn a_refusal_is_not_shown_on_another_conversation(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    write(&deck, cx, "refused");
    act(&deck, cx, |d, _, _| {
        d.pending = Some(Pending {
            key: ORC.into(),
            images: vec![],
            body: "refused".into(),
        });
    });
    select(&deck, cx, WORKER);
    act(&deck, cx, |d, w, cx| {
        let refusal = json!({"kind":"result","message":"A provider prompt requires review"});
        d.receive(update(refusal), w, cx);
        assert!(d.pending.is_none() && d.uncertain.is_empty());
        assert_eq!(d.status, "", "the Orc's refusal is shown on the worker");
    });
    select(&deck, cx, ORC);
    assert_eq!(draft(&deck, cx), "refused");
    assert_eq!(
        act(&deck, cx, |d, _, _| d.status.clone()),
        "A provider prompt requires review"
    );
}

#[gpui::test]
fn keyboard_search_selects_without_sending_or_changing_a_draft(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    write(&deck, cx, "Keep this draft");
    cx.simulate_keystrokes("cmd-k");
    act(&deck, cx, |d, w, c| {
        assert!(d.searching);
        d.query.update(c, |q, c| q.set_value("worker", w, c));
    });
    cx.simulate_keystrokes("enter");
    act(&deck, cx, |d, _, _| {
        assert!(!d.searching && d.pending.is_none());
        assert_eq!(d.key(), WORKER);
    });
    cx.simulate_keystrokes("alt-cmd-up");
    assert_eq!(draft(&deck, cx), "Keep this draft");
    cx.simulate_keystrokes("cmd-k escape");
    act(&deck, cx, |d, _, _| assert!(!d.searching));
}

fn count_notifications(deck: &Entity<Deck>, cx: &mut VisualTestContext) -> Rc<Cell<usize>> {
    let notifications = Rc::new(Cell::new(0));
    cx.update(|_, app| {
        let count = notifications.clone();
        app.observe(deck, move |_, _| count.set(count.get() + 1))
            .detach();
    });
    notifications
}

#[gpui::test]
fn empty_history_pages_notify_only_when_the_view_changes(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    let epoch = act(&deck, cx, |d, _, _| d.epoch);
    let notifications = count_notifications(&deck, cx);
    let mut deliver = |update| {
        act(&deck, cx, |d, w, c| d.receive(update, w, c));
        notifications.replace(0)
    };

    // The adapter advances over terminal output even when chat has no new rows.
    assert_eq!(deliver(empty_page(epoch, true)), 0);
    assert_eq!(deliver(empty_page(epoch, false)), 1);
    assert_eq!(deliver(empty_page(epoch, false)), 0);
    assert_eq!(deliver(page(epoch, "visible")), 1);
    assert_eq!(deliver(empty_page(epoch, true)), 1);
    assert_eq!(deliver(empty_page(epoch, true)), 0);
    assert_eq!(
        deliver(Update::HistoryError {
            id: ORC.into(),
            epoch,
            message: "Reading failed".into(),
        }),
        1
    );
    assert_eq!(deliver(empty_page(epoch, false)), 1, "clear the error");
    act(&deck, cx, |d, _, _| {
        assert!(d.history_error.is_empty() && !d.loading);
        assert_eq!(d.events.len(), 1);
        assert_eq!(d.events[0].text, "visible");
    });

    cx.simulate_keystrokes("cmd-r");
    notifications.set(0);
    act(&deck, cx, |d, w, c| {
        d.receive(empty_page(epoch, false), w, c)
    });
    assert_eq!(notifications.get(), 0, "ignore stale pages during reload");
    act(&deck, cx, |d, w, c| {
        assert!(d.loading && d.replace_history && d.events.len() == 1);
        d.receive(empty_page(d.epoch, true), w, c);
        assert!(d.loading && !d.replace_history && d.events.is_empty());
    });
    assert_eq!(notifications.get(), 1, "replace the preserved transcript");
}

#[gpui::test]
#[ignore = "manual timing, run with --ignored --nocapture"]
fn benchmark_empty_history_pages(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    let epoch = act(&deck, cx, |d, w, c| {
        d.receive(page(d.epoch, "visible"), w, c);
        d.epoch
    });
    let notifications = count_notifications(&deck, cx);
    // Each run starts and ends with loading off. Flush GPUI after every page.
    for transitions in [0, 10, 100] {
        let pages: Vec<_> = (1..=100)
            .map(|i| empty_page(epoch, (i * transitions / 100) % 2 == 1))
            .collect();
        let start = std::time::Instant::now();
        for update in pages {
            act(&deck, cx, |d, w, c| d.receive(update, w, c));
        }
        eprintln!(
            "{transitions} loading transitions: {:?}, {} notifications",
            start.elapsed(),
            notifications.replace(0)
        );
    }
}

#[gpui::test]
fn reload_preserves_history_draft_and_selection_until_a_fresh_page(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    write(&deck, cx, "héllo 検証");
    let selection = vec![(1..3, true)];
    let original = act(&deck, cx, |d, w, c| {
        d.draft
            .update(c, |input, c| input.set_selections(selection.clone(), c));
        d.receive(page(d.epoch, "old"), w, c);
        d.epoch
    });
    cx.simulate_keystrokes("cmd-r");
    act(&deck, cx, |d, w, c| {
        assert!(d.epoch > original && d.loading);
        assert_eq!(d.events[0].text, "old");
        d.receive(page(original, "stale"), w, c);
        assert_eq!(d.events.len(), 1);
        d.receive(page(d.epoch, "fresh"), w, c);
        assert_eq!(d.events.len(), 1);
        assert_eq!(d.events[0].text, "fresh");
        assert!(d.pending.is_none());
    });
    select(&deck, cx, WORKER);
    select(&deck, cx, ORC);
    assert_eq!(draft(&deck, cx), "héllo 検証");
    assert_eq!(
        act(&deck, cx, |d, _, c| d.draft.read(c).selections()),
        selection
    );
}

fn commands(deck: &Entity<Deck>, cx: &mut VisualTestContext) -> Vec<Value> {
    act(deck, cx, |d, _, _| {
        let captured = d.pipe.captured.as_ref().unwrap();
        std::iter::from_fn(|| captured.try_recv().ok()).collect()
    })
}

#[gpui::test]
fn disconnected_startup_can_compose_without_falling_into_a_session(cx: &mut TestAppContext) {
    let (deck, cx) = startup(cx);
    act(&deck, cx, |d, w, c| {
        assert!(matches!(d.connection, Connection::Connecting));
        assert_eq!(d.hold(), Some("Connecting…"));
        d.receive(
            Update::Offline {
                message: "not available".into(),
            },
            w,
            c,
        );
        assert_eq!(d.hold(), Some("Broker offline"));
    });
    cx.simulate_keystrokes("cmd-n");
    cx.simulate_input("private draft");
    cx.simulate_keystrokes("enter");
    act(&deck, cx, |d, w, c| {
        assert!(d.initialized && d.pending.is_none());
        d.receive(fleet("Idle"), w, c);
        assert!(d.selected.is_none() && d.online());
    });
    assert_eq!(draft(&deck, cx), "private draft");
    let sent = commands(&deck, cx);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["kind"], "select");
    assert!(sent[0]["id"].is_null());
}

#[gpui::test]
fn multiline_enter_is_local_and_recovery_only_reselects(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    commands(&deck, cx);
    cx.simulate_input("first line");
    cx.simulate_keystrokes("shift-enter");
    cx.simulate_input("second line");
    assert_eq!(draft(&deck, cx), "first line\nsecond line");
    assert!(commands(&deck, cx).is_empty());
    cx.simulate_keystrokes("enter enter");
    let sent = commands(&deck, cx);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["kind"], "submit");
    assert_eq!(sent[0]["id"], ORC);
    assert_eq!(sent[0]["message"], "first line\nsecond line");
    act(&deck, cx, |d, w, c| {
        assert!(d.pending.is_some());
        d.receive(
            Update::Closed {
                message: "lost".into(),
            },
            w,
            c,
        );
        assert_eq!(d.hold(), Some("Adapter closed"));
    });
    cx.simulate_keystrokes("cmd-r");
    let selected = commands(&deck, cx);
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0]["kind"], "select");
    assert_eq!(selected[0]["id"], ORC);
    act(&deck, cx, |d, w, c| {
        d.receive(fleet("Idle"), w, c);
        assert!(d.uncertain.contains(ORC));
    });
    cx.simulate_keystrokes("enter");
    assert!(commands(&deck, cx).is_empty());
    assert_eq!(draft(&deck, cx), "first line\nsecond line");
}

#[gpui::test]
fn file_filter_arrows_and_return_do_not_edit_or_submit_the_draft(cx: &mut TestAppContext) {
    let (deck, cx) = open(cx);
    commands(&deck, cx);
    write(&deck, cx, "stay here");
    cx.simulate_resize(size(px(860.), px(560.)));
    cx.simulate_keystrokes("cmd-p");
    cx.run_until_parked();
    cx.simulate_input("cargo.");
    cx.simulate_keystrokes("down enter");
    act(&deck, cx, |d, _, _| {
        assert!(d.files);
        assert_eq!(
            d.inspector.active_path(),
            Some(d.inspector.root.join("Cargo.toml").as_path())
        );
        assert!(d.inspector.editor.is_some(), "{}", d.inspector.error);
    });
    cx.simulate_keystrokes("cmd-p");
    cx.simulate_input("readme");
    cx.simulate_keystrokes("enter");
    act(&deck, cx, |d, _, _| {
        assert_eq!(
            d.inspector.active_path(),
            Some(d.inspector.root.join("README.md").as_path())
        );
    });
    cx.simulate_keystrokes("cmd-p escape");
    act(&deck, cx, |d, w, c| {
        assert!(d.draft.focus_handle(c).is_focused(w))
    });
    assert_eq!(draft(&deck, cx), "stay here");
    assert!(commands(&deck, cx).is_empty());
}
