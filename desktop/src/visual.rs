//! Opt-in self-test for the real Metal window. Only built with visual-test.
//! No global keystrokes or screen capture. The driver owns the temporary broker.
use super::*;
use std::time::Duration;

mod stages;
#[cfg(test)]
mod tests;

fn key(key: &'static str, w: &mut Window, cx: &mut App) {
    draw_frame(w, cx);
    w.dispatch_event(
        PlatformInput::KeyDown(KeyDownEvent {
            keystroke: Keystroke::parse(key).unwrap(),
            is_held: false,
            prefer_character_input: false,
        }),
        cx,
    );
}
// Metal snapshots use GPUI's last completed scene. An occluded window
// may skip display-link ticks for the entire test. Draw outside the Deck
// update, both to flush layout and to hit-test the correct frame.
fn draw_frame(w: &mut Window, cx: &mut App) {
    w.refresh();
    w.draw(cx).clear(cx);
}

fn capture(name: &str, cx: &mut AsyncWindowContext) {
    cx.update(draw_frame).unwrap();
    cx.update(|w, c| {
        draw_frame(w, c);
        save_frame(name, w);
    })
    .unwrap();
}

fn save_frame(name: &str, w: &mut Window) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/proof-phase2");
    std::fs::create_dir_all(&dir).unwrap();
    let image = w
        .render_to_image()
        .expect("Render the actual GPUI Metal frame");
    eprintln!("{}: {} by {}", name, image.width(), image.height());
    let lit = image
        .pixels()
        .filter(|pixel| pixel[0] > 170 && pixel[1] > 170 && pixel[2] > 170)
        .count();
    image.save(dir.join(format!("{name}.png"))).unwrap();
    let mint = image
        .pixels()
        .filter(|p| p[1] > 160 && p[1].saturating_sub(p[0]) > 45 && p[2] > 130)
        .count();
    assert!(mint > 60, "missing Cyberdeck icon in {name}");
    assert!(lit > 1500, "rendered {name} has no legible foreground");
}
pub fn start(window: &Window, cx: &mut Context<Deck>) {
    let Ok(stage) = std::env::var("CYBERDECK_VISUAL_STAGE") else {
        return;
    };
    let socket = PathBuf::from(std::env::var("CYBERDECK_BROKER_SOCKET").unwrap());
    assert_eq!(socket.file_name().unwrap(), "broker.sock");
    let dir = socket.parent().unwrap();
    assert_eq!(dir.parent().unwrap(), std::path::Path::new("/private/tmp"));
    assert!(
        dir.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("cd-desk-")
    );
    assert!(dir.join("alive").is_file());
    let dir = dir.to_owned();
    cx.spawn_in(window, async move |view, cx| {
        for n in 0..180 {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let ready = view
                .update_in(cx, |v, w, _| {
                    if n == 0 {
                        w.resize(size(px(1410.), px(840.)));
                    }
                    v.events.iter().any(|e| {
                        e.kind == "turn"
                            && e.text.contains(if stage == "reopen" {
                                "slow native quit"
                            } else {
                                "sample project"
                            })
                    })
                })
                .unwrap();
            if ready {
                break;
            }
        }
        if stages::run(&stage, &view, &dir, cx).await {
            cx.update(|w, c| key("cmd-q", w, c)).unwrap();
            return;
        }
        let sequence = if stage == "reopen" {
            vec!["reopened"]
        } else {
            vec![
                "conversation",
                "workspace",
                "wide-files",
                "fleet",
                "new",
                "configured",
                "reply",
                "closing",
            ]
        };
        for name in sequence {
            let shortcut = match name {
                "workspace" | "fleet" => Some("cmd-3"),
                "wide-files" => Some("cmd-2"),
                "new" => Some("cmd-n"),
                "reply" => Some("cmd-1"),
                _ => None,
            };
            if let Some(shortcut) = shortcut {
                cx.update(|w, c| key(shortcut, w, c)).unwrap();
            }
            view.update_in(cx, |v, w, c| {
                assert!(v.online(), "{} {}", v.connection.detail(), v.status);
                match name {
                    "workspace" => {
                        assert!(v.files && !v.wide);
                        let path = v.inspector.root.join("src/main.rs");
                        v.inspector
                            .expanded
                            .insert(path.parent().unwrap().to_owned());
                        v.refresh_files(c);
                        v.open_file(path, w, c);
                    }
                    "wide-files" => assert!(v.files && v.wide),
                    "fleet" => assert!(!v.files && v.wide),
                    "new" => assert!(v.selected.is_none()),
                    "configured" => {
                        assert!(v.selected.is_none() && v.efforts.iter().any(|e| e == "high"));
                        v.launch.provider = "codex".into();
                        assert!(v.provider().unwrap().read_approval.is_some());
                        v.launch.effort = "high".into();
                        v.model.update(c, |f, c| f.set_value("gpt-5.6-sol", w, c));
                        assert!(v.hold().is_none() && !v.launch.write);
                    }
                    "reply" => {
                        let id = v
                            .sessions
                            .values()
                            .find(|s| s.name == "Workspace tour")
                            .unwrap()
                            .id
                            .clone();
                        v.select(Some(id), w, c);
                        assert!(!v.files && !v.wide);
                        v.draft.update(c, |d, c| {
                            d.set_value("Hello from GPUI", w, c);
                            d.focus(w, c)
                        });
                    }
                    "closing" => {
                        v.layout(true, true, w, c);
                        v.split.change(Edge::Fleet, true, true, Some(0.30));
                        v.split.change(Edge::Workspace, true, true, Some(0.62));
                        let worker = v
                            .sessions
                            .values()
                            .find(|s| s.name == "Review the example")
                            .unwrap()
                            .id
                            .clone();
                        assert_ne!(v.views[0].iter().find(|r| r.depth > 0).unwrap().key, worker);
                        v.select(Some(worker), w, c);
                        v.draft.update(c, |d, c| {
                            d.set_value("slow native quit and reopen", w, c);
                            d.focus(w, c)
                        });
                    }
                    _ => {}
                }
                c.notify();
            })
            .unwrap();
            cx.background_executor()
                .timer(Duration::from_millis(1050))
                .await;
            if name == "reply" || name == "closing" {
                cx.update(|w, c| key("enter", w, c)).unwrap();
                for _ in 0..180 {
                    cx.background_executor()
                        .timer(Duration::from_millis(180))
                        .await;
                    if view
                        .update_in(cx, |v, _, _| {
                            if name == "closing" {
                                v.pending.is_none() && v.status == "Submitted to broker"
                            } else {
                                v.events
                                    .iter()
                                    .any(|e| e.kind == "turn" && e.text.contains("Hello from GPUI"))
                            }
                        })
                        .unwrap()
                    {
                        break;
                    }
                }
            }
            view.update_in(cx, |v, _, _| match name {
                "conversation" => assert!(
                    v.events.iter().any(|e| e.kind == "turn"),
                    "{}",
                    v.history_error
                ),
                "workspace" => assert!(v.inspector.editor.is_some(), "{}", v.inspector.error),
                "reply" => assert!(
                    v.events
                        .iter()
                        .any(|e| e.kind == "turn" && e.text.contains("Hello from GPUI")),
                    "{} {:?}",
                    v.status,
                    v.hold()
                ),
                "closing" => assert_eq!(v.status, "Submitted to broker"),
                "reopened" => {
                    assert!(v.sidebar && v.wide && v.files);
                    let (fleet, workspace) = v.split.fractions();
                    assert_eq!(fleet[3], Some(0.30));
                    assert_eq!(workspace, Some(1.0 - 0.62));
                    assert_eq!(v.session().unwrap().name, "Review the example");
                    assert!(
                        v.events
                            .iter()
                            .any(|e| e.kind == "turn" && e.text.contains("slow native quit"))
                    );
                    assert!(!v.events.iter().any(|e| e.text.contains("Hello from GPUI")));
                }
                _ => {}
            })
            .unwrap();
            if name != "closing" {
                capture(name, cx);
            }
            if name == "fleet" {
                stages::fleet_density(&view, cx);
            }
            if name == "closing" || name == "reopened" {
                cx.update(|w, c| key("cmd-q", w, c)).unwrap();
            }
        }
    })
    .detach();
}

pub struct Logger;
impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Warn
    }
    fn log(&self, r: &log::Record) {
        static I: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if self.enabled(r.metadata()) && I.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 10 {
            eprintln!("{} {}", r.target(), r.args());
        }
    }
    fn flush(&self) {}
}
