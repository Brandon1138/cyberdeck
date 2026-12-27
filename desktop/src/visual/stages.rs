//! Extra stages for the visual-test build, one per `CYBERDECK_VISUAL_STAGE`.
//! `desktop/tests/interactions.mjs` owns the private broker and stands in for the
//! operator. The two sides take turns through marker files in the fixture folder.
use super::*;
use std::path::Path;

type View = WeakEntity<Deck>;

/// Two fixture sessions cannot exercise a long hierarchy. Swap in sample
/// rows for a single synchronous drawing pass, then restore the real snapshot
/// before input or adapter events resume. This never selects a synthetic ID.
pub(super) fn fleet_density(view: &View, cx: &mut AsyncWindowContext) {
    cx.update(|w, c| {
        let original = view
            .update(c, |v, _| {
                assert!(v.wide && v.sidebar && !v.files && v.tab == 0);
                let mut parent = v.session().unwrap().clone();
                let original = (
                    std::mem::take(&mut v.sessions),
                    std::mem::take(&mut v.views[0]),
                    std::mem::take(&mut v.folded),
                    std::mem::replace(&mut v.notice, "Synthetic Fleet · Layout test".into()),
                );
                parent.orc = true;
                parent.unread = false;
                parent.preview = Some("The example project has two files worth opening.".into());
                v.views[0].push(Row {
                    key: parent.cwd.clone(),
                    depth: 0,
                    label: Some("Example".into()),
                });
                v.views[0].push(Row {
                    key: parent.id.clone(),
                    depth: 1,
                    label: None,
                });
                v.sessions.insert(parent.id.clone(), parent.clone());
                for (ix, (depth, name, status)) in [
                    (2, "Review changes in the workspace", "Working"),
                    (2, "Test keyboard navigation", "Needs you"),
                    (2, "Check draft recovery", "Idle"),
                    (2, "Read-only source explorer", "Working"),
                    (3, "Review symlinks and long file names", "Message held"),
                    (3, "Check Unicode paths", "Idle"),
                    (1, "Minimum window size", "Idle"),
                    (
                        1,
                        "Accessibility and keyboard shortcuts across every layout",
                        "Idle",
                    ),
                    (1, "Verification", "Working"),
                    (2, "Compare captured frames", "Working"),
                    (2, "Confirm packaging", "Idle"),
                    (
                        1,
                        "Explore a much longer localized workspace title · 操作確認",
                        "Idle",
                    ),
                    (1, "Run the fixture", "Starting"),
                    (1, "Inspect the release", "Idle"),
                ]
                .into_iter()
                .enumerate()
                {
                    let id = format!("sample-{ix}");
                    let sample = Session {
                        id: id.clone(),
                        name: name.into(),
                        status: status.into(),
                        preview: (ix == 2).then(|| "The draft survived the restart.".into()),
                        unread: matches!(ix, 2 | 5 | 7),
                        orc: ix == 8,
                        pinned: ix == 6,
                        controlled: ix == 7,
                        native: ix == 11,
                        ..parent.clone()
                    };
                    if ix == 3 {
                        v.folded.insert(id.clone());
                    }
                    v.views[0].push(Row {
                        key: id.clone(),
                        depth,
                        label: None,
                    });
                    v.sessions.insert(id, sample);
                }
                original
            })
            .unwrap();
        for (wide, name) in [(true, "sample-wide"), (false, "sample-compact")] {
            view.update(c, |v, c| {
                v.wide = wide;
                c.notify();
            })
            .unwrap();
            draw_frame(w, c);
            draw_frame(w, c);
            save_frame(name, w);
        }
        view.update(c, |v, c| {
            (v.sessions, v.views[0], v.folded, v.notice) = original;
            v.wide = true;
            c.notify();
        })
        .unwrap();
        draw_frame(w, c);
    })
    .unwrap();
}

pub async fn run(stage: &str, view: &View, dir: &Path, cx: &mut AsyncWindowContext) -> bool {
    match stage {
        "splits" => splits(view, cx).await,
        "focus" => focus(view, cx).await,
        "review" => review(view, cx).await,
        "attention" => attention(view, dir, cx).await,
        "recovery" => recovery(view, dir, cx).await,
        _ => return false,
    }
    true
}

async fn review(view: &View, cx: &mut AsyncWindowContext) {
    until(view, cx, "fenced reply", |v| {
        turns(v, "collect_changes") == 1
    })
    .await;
    capture("code", cx);
    let orc = with(view, cx, |v, _, _| v.selected.clone());
    press(cx, "cmd-k").await;
    with(view, cx, |v, w, c| {
        assert!(v.searching);
        v.query
            .update(c, |q, c| q.set_value("Review the example", w, c));
    });
    pause(cx, 300).await;
    capture("search", cx);
    press(cx, "enter").await;
    with(view, cx, |v, _, _| {
        assert_eq!(v.key(), named(v, "Review the example"));
        assert!(!v.searching);
    });
    press(cx, "alt-cmd-up").await;
    with(view, cx, |v, _, _| assert_eq!(v.selected, orc));
    press(cx, "cmd-p").await;
    let mut filtered = false;
    for _ in 0..100 {
        filtered = with(view, cx, |v, w, c| {
            v.inspector.filter_visible("readme", w, c)
        });
        if filtered {
            break;
        }
        pause(cx, 100).await;
    }
    assert!(filtered, "⌘P did not focus the file filter");
    pause(cx, 200).await;
    capture("files-search", cx);
    press(cx, "enter").await;
    until(view, cx, "open filtered file", |v| {
        v.inspector.editor.is_some()
    })
    .await;
    with(view, cx, |v, w, c| {
        assert_eq!(
            v.inspector.active_path(),
            Some(v.inspector.root.join("README.md").as_path())
        );
        assert!(v.pending.is_none());
        v.open_file(v.inspector.root.join("src/main.rs"), w, c);
    });
    until(view, cx, "active preview", |v| v.inspector.editor.is_some()).await;
    press(cx, "cmd-shift-g").await;
    wait_for_change(view, cx, "README.md", "local changes").await;
    press(cx, "down").await;
    wait_for_change(view, cx, "src/main.rs", "Ready ·").await;
    pause(cx, 500).await;
    capture("changes", cx);
    press(cx, "down").await;
    wait_for_change(view, cx, "notes.md", "Review checklist").await;
    press(cx, "up").await;
    wait_for_change(view, cx, "src/main.rs", "Ready ·").await;
    with(view, cx, |v, w, c| {
        v.reload_workspace(w, c);
        v.split.change(Edge::Workspace, v.wide, true, Some(1.));
        c.notify();
    });
    pause(cx, 800).await;
    wait_for_change(view, cx, "src/main.rs", "Ready ·").await;
    capture("changes-narrow", cx);
    press(cx, "enter").await;
    until(view, cx, "preview working source from diff", |v| {
        v.inspector.editor.is_some()
            && v.inspector.active_path() == Some(v.inspector.root.join("src/main.rs").as_path())
    })
    .await;
    with(view, cx, |v, _, c| {
        assert!(!v.inspector.showing_change("src/main.rs", "Ready ·", c));
        assert!(
            v.inspector
                .editor
                .as_ref()
                .unwrap()
                .read(c)
                .value()
                .contains("Ready ·")
        );
        assert!(v.pending.is_none());
    });
    capture("tabs-narrow", cx);
    with(view, cx, |v, _, _| {
        assert!(v.files && v.inspector.editor.is_some());
        assert_eq!(
            v.inspector.active_path(),
            Some(v.inspector.root.join("src/main.rs").as_path())
        );
    });
}

async fn wait_for_change(view: &View, cx: &mut AsyncWindowContext, path: &str, contained: &str) {
    for _ in 0..120 {
        if with(view, cx, |v, _, c| {
            v.inspector.showing_change(path, contained, c)
        }) {
            return;
        }
        pause(cx, 150).await;
    }
    panic!("Expected a visible diff for {path}");
}

async fn pause(cx: &mut AsyncWindowContext, ms: u64) {
    cx.background_executor()
        .timer(Duration::from_millis(ms))
        .await;
}
fn with<R>(
    view: &View,
    cx: &mut AsyncWindowContext,
    f: impl FnOnce(&mut Deck, &mut Window, &mut Context<Deck>) -> R,
) -> R {
    view.update_in(cx, f).expect("Desktop closed early")
}
async fn press(cx: &mut AsyncWindowContext, shortcut: &'static str) {
    cx.update(|w, c| key(shortcut, w, c)).unwrap();
    pause(cx, 150).await;
}
async fn until(
    view: &View,
    cx: &mut AsyncWindowContext,
    label: &str,
    check: impl Fn(&Deck) -> bool,
) {
    for _ in 0..300 {
        if with(view, cx, |v, _, _| check(v)) {
            return;
        }
        pause(cx, 150).await;
    }
    let seen = with(view, cx, |v, _, _| {
        let fleet: Vec<_> = v.sessions.values().map(|s| (&s.name, &s.status)).collect();
        format!(
            "online {}, {:?}, {:?}, {:?}, {fleet:?}",
            v.online(),
            v.connection.detail(),
            v.status,
            v.history_error
        )
    });
    panic!("Timed out waiting for {label}: {seen}");
}
fn mark(dir: &Path, name: &str) {
    std::fs::write(dir.join(name), "").unwrap();
}
fn write(v: &mut Deck, text: &'static str, w: &mut Window, c: &mut Context<Deck>) {
    v.draft.update(c, |d, c| {
        d.set_value(text, w, c);
        d.focus(w, c);
    });
}
fn named(v: &Deck, name: &str) -> String {
    let found = v.sessions.values().find(|s| s.name == name);
    found.unwrap().id.clone()
}
fn turns(v: &Deck, text: &str) -> usize {
    let hits = v.events.iter();
    hits.filter(|e| e.kind == "turn" && e.text.contains(text))
        .count()
}

/// What an unrelated event must never move.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    selected: Option<String>,
    epoch: u64,
    draft: String,
}
fn place(v: &Deck, c: &App) -> Place {
    Place {
        selected: v.selected.clone(),
        epoch: v.epoch,
        draft: v.draft.read(c).value().to_string(),
    }
}

/// Fleet share of the window, after checking that the composer still fits.
fn fleet_share(v: &Deck, w: &Window) -> f32 {
    let width = f32::from(w.viewport_size().width);
    let widths = v.split.widths(width, v.sidebar, v.wide, v.files);
    let chat = width - widths.left - widths.right;
    assert!(chat >= 305.9, "composer squeezed to {chat} in {widths:?}");
    assert_eq!(v.files, widths.right > 0.);
    assert_eq!(v.sidebar, widths.left > 0.);
    widths.left / width
}
fn workspace_edge(v: &Deck, w: &Window) -> f32 {
    let width = f32::from(w.viewport_size().width);
    1. - v.split.widths(width, v.sidebar, v.wide, v.files).right / width
}
fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.005
}

/// Positions are shares of the window. Each event waits for a frame, as the drag
/// overlay only exists after the press has been rendered.
async fn mouse(
    cx: &mut AsyncWindowContext,
    event: impl Fn(Point<Pixels>) -> PlatformInput,
    x: f32,
) {
    cx.update(|w, c| {
        draw_frame(w, c);
        let window = w.viewport_size();
        let at = point(window.width * x, window.height * 0.5);
        w.dispatch_event(event(at), c);
    })
    .unwrap();
    pause(cx, 90).await;
}
fn down(position: Point<Pixels>, click_count: usize) -> PlatformInput {
    PlatformInput::MouseDown(MouseDownEvent {
        position,
        click_count,
        ..Default::default()
    })
}
fn up(position: Point<Pixels>, click_count: usize) -> PlatformInput {
    PlatformInput::MouseUp(MouseUpEvent {
        position,
        click_count,
        ..Default::default()
    })
}
fn held(position: Point<Pixels>) -> PlatformInput {
    PlatformInput::MouseMove(MouseMoveEvent {
        position,
        pressed_button: Some(MouseButton::Left),
        ..Default::default()
    })
}
async fn drag(view: &View, cx: &mut AsyncWindowContext, from: f32, to: f32) {
    mouse(cx, |at| down(at, 1), from).await;
    with(view, cx, |v, _, _| {
        assert!(v.split.dragging.is_some(), "no divider at {from}")
    });
    mouse(cx, held, (from + to) / 2.).await;
    mouse(cx, held, to).await;
    mouse(cx, |at| up(at, 1), to).await;
    with(view, cx, |v, _, _| {
        assert!(v.split.dragging.is_none(), "drag outlived its release")
    });
}
async fn double_click(cx: &mut AsyncWindowContext, x: f32) {
    for clicks in [1, 2] {
        mouse(cx, |at| down(at, clicks), x).await;
        mouse(cx, |at| up(at, clicks), x).await;
    }
}

async fn splits(view: &View, cx: &mut AsyncWindowContext) {
    with(view, cx, |v, w, c| {
        write(v, "Draft kept across layouts", w, c)
    });
    let (before, preset) = with(view, cx, |v, w, c| (place(v, c), fleet_share(v, w)));
    for (shortcut, wide, files) in [
        ("cmd-2", true, false),
        ("cmd-3", true, true),
        ("cmd-1", false, true),
        ("cmd-3", false, false),
    ] {
        press(cx, shortcut).await;
        with(view, cx, |v, w, c| {
            assert_eq!((v.wide, v.files, v.sidebar), (wide, files, true));
            fleet_share(v, w);
            assert_eq!(place(v, c), before, "after {shortcut}");
        });
    }

    // Each layout remembers its own Fleet width.
    drag(view, cx, preset, 0.3).await;
    capture("split-dragged", cx);
    let dragged = with(view, cx, |v, w, _| fleet_share(v, w));
    assert!(near(dragged, 0.3), "Fleet is at {dragged}");
    press(cx, "cmd-2").await;
    let wide = with(view, cx, |v, w, _| fleet_share(v, w));
    assert!(wide > 0.4, "compact width leaked into wide Fleet: {wide}");
    press(cx, "cmd-1").await;
    for sidebar in [false, true] {
        press(cx, "cmd-b").await;
        with(view, cx, |v, w, _| {
            assert_eq!(v.sidebar, sidebar);
            fleet_share(v, w);
        });
    }
    let restored = with(view, cx, |v, w, _| fleet_share(v, w));
    assert!(near(restored, 0.3), "Fleet returned at {restored}");

    // The workspace has one width, shared by compact and wide Fleet.
    press(cx, "cmd-3").await;
    let edge = with(view, cx, |v, w, _| workspace_edge(v, w));
    drag(view, cx, edge, 0.62).await;
    for shortcut in ["cmd-2", "cmd-1"] {
        press(cx, shortcut).await;
        let edge = with(view, cx, |v, w, _| {
            fleet_share(v, w);
            workspace_edge(v, w)
        });
        assert!(near(edge, 0.62), "workspace is at {edge} after {shortcut}");
    }

    // The minimum window clamps both panes. Growing again restores the choices.
    let full = with(view, cx, |_, w, _| w.viewport_size());
    with(view, cx, |_, w, _| w.resize(size(px(860.), px(560.))));
    pause(cx, 900).await;
    for shortcut in ["cmd-2", "cmd-1"] {
        press(cx, shortcut).await;
        with(view, cx, |v, w, _| {
            fleet_share(v, w);
        });
    }
    capture("split-narrow", cx);
    with(view, cx, |_, w, _| {
        w.resize(full);
    });
    pause(cx, 900).await;
    let edge = with(view, cx, |v, w, _| workspace_edge(v, w));
    assert!(near(edge, 0.62), "workspace regrew to {edge}");
    double_click(cx, edge).await;
    let reset = with(view, cx, |v, w, _| workspace_edge(v, w));
    assert!(near(reset, 0.55), "workspace preset is {reset}");
    press(cx, "cmd-3").await;
    double_click(cx, 0.3).await;
    with(view, cx, |v, w, c| {
        let share = fleet_share(v, w);
        assert!(near(share, preset), "Fleet reset to {share}, not {preset}");
        assert_eq!(place(v, c), before);
    });
}

/// Removing the focused input must not take the window's shortcuts with it.
/// Runs every case before failing, so one report names all of them.
async fn focus(view: &View, cx: &mut AsyncWindowContext) {
    let orc = with(view, cx, |v, _, _| v.selected.clone());
    let mut dead = vec![];
    for case in [
        "⌘K, ⌘K",
        "⌘K, ⌘B",
        "⌘3, click in the preview, ⌘3",
        "⌘N, click in the model field, choose a conversation",
    ] {
        match case {
            "⌘K, ⌘K" => {
                press(cx, "cmd-k").await;
                press(cx, "cmd-k").await;
            }
            "⌘K, ⌘B" => {
                press(cx, "cmd-k").await;
                press(cx, "cmd-b").await;
            }
            "⌘3, click in the preview, ⌘3" => {
                press(cx, "cmd-3").await;
                with(view, cx, |v, w, c| {
                    let file = v.inspector.root.join("README.md");
                    v.open_file(file, w, c);
                });
                until(view, cx, "file preview", |v| v.inspector.editor.is_some()).await;
                with(view, cx, |v, w, c| {
                    let editor = v.inspector.editor.clone().unwrap();
                    editor.update(c, |e, c| e.focus(w, c));
                });
                pause(cx, 150).await;
                press(cx, "cmd-3").await;
            }
            _ => {
                press(cx, "cmd-n").await;
                with(view, cx, |v, w, c| {
                    v.model.update(c, |m, c| m.focus(w, c));
                });
                pause(cx, 150).await;
                with(view, cx, |v, w, c| v.select(orc.clone(), w, c));
                pause(cx, 150).await;
            }
        }
        press(cx, "cmd-2").await;
        let alive = with(view, cx, |v, w, c| {
            let alive = v.wide;
            v.wide = false;
            v.sidebar = true;
            v.searching = false;
            v.query.update(c, |q, c| q.set_value("", w, c));
            if v.files {
                v.toggle_files(w, c);
            }
            v.draft.update(c, |d, c| d.focus(w, c));
            c.notify();
            alive
        });
        pause(cx, 150).await;
        if !alive {
            dead.push(case);
        }
    }
    assert!(dead.is_empty(), "⌘2 stops working after: {dead:#?}");
}

async fn attention(view: &View, dir: &Path, cx: &mut AsyncWindowContext) {
    const ASK: &str = "needs operator approval";
    const REFUSED: &str = "Must not reach an approval prompt";
    let (orc, worker) = with(view, cx, |v, w, c| {
        write(v, "Unsent note to the Orc", w, c);
        (v.selected.clone(), named(v, "Review the example"))
    });
    let before = with(view, cx, |v, _, c| place(v, c));
    mark(dir, "seen-ready");
    until(view, cx, "worker approval", |v| {
        v.sessions[&worker].status == "Needs you"
    })
    .await;
    capture("attention", cx);
    with(view, cx, |v, w, c| {
        assert_eq!(place(v, c), before, "attention moved the conversation");
        // Both fixture processes are workers. The CLI projects them into
        // Standalone workers. Delegation by itself does not make an Orc.
        assert!(v.views[0].iter().any(|r| r.key == worker && r.depth > 0));
        assert_eq!(v.sessions[&worker].status, "Needs you");
        v.select(Some(worker.clone()), w, c);
        write(v, REFUSED, w, c);
    });
    until(view, cx, "worker history", |v| !v.loading).await;
    press(cx, "enter").await;
    until(view, cx, "refusal", |v| v.pending.is_none()).await;
    with(view, cx, |v, _, c| {
        assert_ne!(v.status, "Submitted to broker");
        assert!(v.hold().is_some_and(|s| s.contains("provider prompt")));
        assert_eq!(place(v, c).draft, REFUSED, "a refused draft was lost");
        assert!(!v.uncertain.contains(&worker), "a refusal is not uncertain");
    });
    mark(dir, "seen-refused");
    until(view, cx, "approved turn", |v| {
        turns(v, ASK) > 0 && v.sessions[&worker].status != "Needs you"
    })
    .await;
    until(view, cx, "unread worker reply", |v| {
        v.sessions[&worker].unread && v.views[1].iter().any(|r| r.key == worker)
    })
    .await;
    with(view, cx, |v, _, _| {
        assert_eq!(turns(v, ASK), 1);
        // Desktop marks only the selected session after a fresh generation check.
        let s = &v.sessions[&worker];
        let read = json!({"kind":"read","id":s.id,"turns":s.turns,"generation":s.generation});
        assert!(v.pipe.try_send(read).is_ok());
    });
    until(view, cx, "reply marked as read", |v| {
        !v.sessions[&worker].unread && !v.loading
    })
    .await;
    capture("attention-cleared", cx);
    with(view, cx, |v, w, c| {
        v.select(orc, w, c);
        assert_eq!(place(v, c).draft, before.draft, "the Orc draft was lost");
    });
}

async fn recovery(view: &View, dir: &Path, cx: &mut AsyncWindowContext) {
    with(view, cx, |v, w, c| {
        write(v, "Never sent while offline", w, c)
    });
    press(cx, "cmd-2").await;
    press(cx, "cmd-3").await;
    let (before, sessions, history) = with(view, cx, |v, _, c| {
        let ids: Vec<_> = v.events.iter().map(|e| e.id.clone()).collect();
        (place(v, c), v.sessions.len(), ids)
    });
    mark(dir, "seen-ready");
    until(view, cx, "broker loss", |v| !v.online()).await;
    press(cx, "enter").await;
    capture("offline", cx);
    with(view, cx, |v, _, c| {
        assert!(v.hold().is_some() && v.pending.is_none());
        assert_eq!(place(v, c), before, "the offline view moved");
        assert_eq!(
            v.sessions.len(),
            sessions,
            "last confirmed Fleet was dropped"
        );
        assert_eq!(v.events.len(), history.len());
    });
    mark(dir, "seen-offline");
    until(view, cx, "broker return", |v| v.online()).await;
    // Leave time for several history polls. A replayed page would show up here.
    pause(cx, 3000).await;
    capture("recovered", cx);
    with(view, cx, |v, _, c| {
        assert!(v.online(), "{}", v.connection.detail());
        assert_eq!(place(v, c), before, "reconnecting moved the conversation");
        assert!(v.wide && v.files && v.sidebar);
        assert!(v.uncertain.is_empty() && v.pending.is_none());
        assert_eq!(v.history_error, "");
        for id in &history {
            let copies = v.events.iter().filter(|e| &e.id == id).count();
            assert_eq!(copies, 1, "event {id} appears {copies} times");
        }
    });
    mark(dir, "seen-recovered");
    until(view, cx, "adapter loss", |v| !v.online()).await;
    press(cx, "enter").await;
    capture("adapter-lost", cx);
    with(view, cx, |v, _, c| {
        assert!(v.hold().is_some() && v.pending.is_none());
        assert!(!v.connection.detail().is_empty());
        assert_eq!(place(v, c), before, "losing the adapter moved the view");
    });
    press(cx, "cmd-r").await;
    until(view, cx, "manual adapter reconnect", |v| {
        v.online() && !v.loading
    })
    .await;
    capture("adapter-restored", cx);
    with(view, cx, |v, _, c| {
        assert!(!v.adapter_closed() && v.selection_sent && v.history_error.is_empty());
        assert_eq!(v.selected, before.selected);
        assert_eq!(place(v, c).draft, before.draft);
        assert!(v.epoch > before.epoch);
        for id in &history {
            assert_eq!(v.events.iter().filter(|e| &e.id == id).count(), 1);
        }
    });
}
