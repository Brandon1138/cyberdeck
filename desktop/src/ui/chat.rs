//! Display helpers only. The CLI supplies capabilities, and Deck::send rechecks every hold.
use super::*;
use std::ops::Range;

pub(super) const MEASURE: f32 = 736.;
pub(super) const IMAGE_LIMIT: usize = 8;
const LONG_MESSAGE: usize = 2400;

pub(super) struct Composer {
    pub hold: Option<&'static str>,
    pub read_only: bool,
    pub can_send: bool,
    pub can_review: bool,
}

impl Composer {
    pub fn new(
        hold: Option<&'static str>,
        session_read_only: bool,
        pending_here: Option<bool>,
        uncertain: bool,
        online: bool,
        body: &str,
    ) -> Self {
        // Only the submitted draft is frozen. A different draft can still be prepared
        // while the single adapter request is outstanding.
        let read_only = session_read_only || pending_here == Some(true);
        let hold = match pending_here {
            Some(false) if online => Some("Sending in another conversation…"),
            _ => hold,
        };
        Self {
            hold,
            read_only,
            can_send: online
                && hold.is_none()
                && pending_here.is_none()
                && !read_only
                && !uncertain
                && !body.trim().is_empty(),
            can_review: uncertain && online && pending_here.is_none(),
        }
    }
}

pub(super) fn add_images(images: &mut Vec<PathBuf>, paths: Vec<PathBuf>) -> String {
    let mut invalid = 0;
    let mut excess = 0;
    let mut duplicates = 0;
    for path in paths {
        let supported = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| {
                ["png", "jpeg", "jpg", "webp"]
                    .iter()
                    .any(|e| ext.eq_ignore_ascii_case(e))
            });
        if !path.is_absolute() || path.to_str().is_none() || !supported {
            invalid += 1;
        } else if images.contains(&path) {
            duplicates += 1;
        } else if images.len() >= IMAGE_LIMIT {
            excess += 1;
        } else {
            images.push(path);
        }
    }
    let mut notes = Vec::new();
    if invalid > 0 {
        notes.push(format!(
            "Skipped {invalid} unsupported. Choose PNG, JPEG or WebP."
        ));
    }
    if excess > 0 {
        notes.push(format!(
            "Skipped {excess} over the {IMAGE_LIMIT}-image limit."
        ));
    }
    if duplicates > 0 {
        notes.push(format!("Already attached · {duplicates}"));
    }
    notes.join(" ")
}

pub(super) fn option(
    id: (&'static str, usize),
    label: impl Into<SharedString>,
    active: bool,
    editable: bool,
) -> Stateful<Div> {
    line()
        .id(id)
        .h(px(31.))
        .px_2p5()
        .rounded_md()
        .border_1()
        .border_color(rgb(if active { 0x50826e } else { LINE }))
        .text_color(rgb(if active { MINT } else { SOFT }))
        .when(active, |s| s.bg(rgba(0x82e6bc12)))
        .when(editable, |s| s.cursor_pointer().hover(|s| s.bg(rgb(HOVER))))
        .child(label.into())
}

fn copy_button(
    id: &'static str,
    hint: &'static str,
    text: SharedString,
    range: Range<usize>,
) -> Stateful<Div> {
    line()
        .id(id)
        .flex_shrink_0()
        .justify_center()
        .size(px(25.))
        .rounded_md()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(SELECT)))
        .active(|s| s.bg(rgb(LINE)))
        .child(icon("copy", 13.).text_color(rgb(MUTED)))
        .tooltip(move |w, c| Tooltip::new(hint).build(w, c))
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text[range.clone()].to_owned()))
        })
}

// Keep the complete diagnostic available even in the minimum-width layout.
pub(super) fn notice(id: &'static str, text: &str) -> Stateful<Div> {
    line()
        .id(id)
        .w_full()
        .gap_2()
        .px_2()
        .py_1()
        .rounded_md()
        .bg(rgba(0xf4c08210))
        .text_size(px(12.5))
        .line_height(px(18.))
        .text_color(rgb(GOLD))
        .child(
            div()
                .id("detail")
                .flex_1()
                .min_w_0()
                .max_h(px(38.))
                .overflow_y_scroll()
                .overflow_x_scroll()
                .child(text.to_owned()),
        )
        .child(copy_button(
            "copy-detail",
            "Copy details",
            text.to_owned().into(),
            0..text.len(),
        ))
}

// A shortcut for a single top-level fenced snippet. Leave ambiguous documents
// to the Markdown renderer. Never reserialize, normalize whitespace or trim code.
fn single_snippet(text: &str) -> Option<Range<usize>> {
    let mut open = None;
    let mut result = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let content = line.trim_start_matches(' ');
        if line.len() - content.len() > 3 {
            continue;
        }
        let Some(mark @ (b'`' | b'~')) = content.as_bytes().first().copied() else {
            continue;
        };
        let width = content.bytes().take_while(|&b| b == mark).count();
        if width < 3 {
            continue;
        }
        let tail = &content[width..];
        if let Some((marker, count, from)) = open {
            if mark == marker && width >= count && tail.trim().is_empty() {
                result = Some(from..start);
                open = None;
            }
        } else if mark != b'`' || !tail.contains('`') {
            if result.is_some() {
                return None;
            }
            open = Some((mark, width, offset));
        }
    }
    result.filter(|range| !range.is_empty())
}

fn author(event: &Event, provider: &str) -> String {
    match (event.kind.as_str(), event.source.as_str()) {
        ("prompt", "human") => "You".into(),
        ("turn", "provider") => provider.to_owned(),
        ("instruction", source) => format!("Instruction · {source}"),
        ("lifecycle", source) => format!("Session · {source}"),
        (kind, source) => format!("{source} · {kind}"),
    }
}

fn day(event: &Event) -> Option<&str> {
    event
        .time
        .split_once('T')
        .map(|(d, _)| d)
        .filter(|d| d.len() == 10)
}

pub(super) fn message(
    event: &Event,
    previous: Option<&Event>,
    provider: &str,
    epoch: u64,
) -> AnyElement {
    let user = event.kind == "prompt" && event.source == "human";
    let lifecycle = event.kind == "lifecycle";
    let instruction = event.kind == "instruction";
    let replay = event.transport.as_deref() == Some("terminal-replay-fallback");
    let title = author(event, provider);
    let time = event
        .time
        .get(11..16)
        .map(|t| format!("{t} UTC"))
        .unwrap_or_default();
    let text: SharedString = event.text.clone().into();
    let key = format!("turn-{epoch}-{}", event.id);
    let mut row = column()
        .id(SharedString::from(key.clone()))
        .w_full()
        .items_center()
        .px_4()
        .pt_3()
        .pb_2();
    if let Some(date) = day(event)
        && previous.and_then(day) != Some(date)
    {
        row = row.child(
            line()
                .w_full()
                .max_w(px(MEASURE))
                .gap_3()
                .pt_1()
                .pb_3()
                .text_size(px(11.5))
                .text_color(rgb(MUTED))
                .child(div().h(px(1.)).bg(rgb(LINE)).flex_1())
                .child(date.to_owned())
                .child(div().h(px(1.)).bg(rgb(LINE)).flex_1()),
        );
    }
    // One selection surface for the entire message, including tables and code.
    // The transcript owns vertical scrolling. Never fetch an embedded resource
    // or hand a recorded link to the OS.
    let content = TextView::markdown(key, text.clone())
        .selectable(true)
        .scrollable(false)
        .image_source(|_| ImageSource::from(SharedString::from("icons/image.svg")))
        .on_link_click(|_, _, _, _| {});
    // Short, single-line broker events share one quiet row. Preserve
    // exceptional, multi-line or replay records with the full byline.
    if lifecycle && !replay && text.len() <= 180 && !text.contains(['\n', '\r']) {
        return row
            .pt_1()
            .pb_1()
            .child(
                line()
                    .w_full()
                    .max_w(px(MEASURE))
                    .min_w_0()
                    .gap_2()
                    .text_size(px(12.5))
                    .line_height(px(19.))
                    .text_color(rgb(MUTED))
                    .child(
                        line()
                            .id("origin")
                            .gap_1p5()
                            .flex_shrink_0()
                            .child(icon("clock", 13.).text_color(rgb(MUTED)))
                            .child(time)
                            .tooltip(move |w, c| Tooltip::new(title.clone()).build(w, c)),
                    )
                    .child(
                        div()
                            .id("record")
                            .min_w_0()
                            .overflow_x_scroll()
                            .child(content),
                    )
                    .child(copy_button(
                        "copy",
                        "Copy session event",
                        text.clone(),
                        0..text.len(),
                    )),
            )
            .into_any_element();
    }
    let mut body = column()
        .w_full()
        .max_w(px(MEASURE))
        .min_w_0()
        .gap_1()
        .when(user, |s| s.items_end());
    let accent = if lifecycle {
        MUTED
    } else if instruction {
        GOLD
    } else {
        MINT
    };
    let mut byline = line()
        .max_w(relative(1.))
        .gap_1p5()
        .text_size(px(12.))
        .text_color(rgb(MUTED))
        .when(!user, |s| {
            let glyph = if lifecycle {
                "clock"
            } else if instruction {
                "network"
            } else {
                "terminal"
            };
            s.child(icon(glyph, 14.).text_color(rgb(accent)))
        })
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .text_color(rgb(if lifecycle { MUTED } else { SOFT }))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(div().flex_shrink_0().child(time))
        .child(copy_button(
            "copy",
            "Copy original message",
            text.clone(),
            0..text.len(),
        ));
    if let Some(range) = single_snippet(&text) {
        byline = byline.child(
            copy_button("code", "Copy code without fences", text.clone(), range)
                .w(px(52.))
                .gap_1()
                .child("Code"),
        );
    }
    body = body.child(byline);
    if replay {
        body = body.child(
            div()
                .text_size(px(12.))
                .text_color(rgb(GOLD))
                .child("Terminal replay"),
        );
    }

    body = body.child(
        div()
            .id("body")
            .min_w_0()
            .overflow_x_scroll()
            .text_size(px(if lifecycle { 13. } else { 15. }))
            .line_height(px(if lifecycle { 20. } else { 24. }))
            .text_color(rgb(if lifecycle { MUTED } else { TEXT }))
            .when(user, |s| {
                s.max_w(relative(0.92))
                    .bg(rgb(0x28282c))
                    .rounded(px(16.))
                    .px_4()
                    .py_2p5()
            })
            .when(!user, |s| s.w_full())
            .when(instruction, |s| {
                s.border_l_1().border_color(rgb(GOLD)).pl_3()
            })
            .child(content),
    );
    if text.len() >= LONG_MESSAGE || text.lines().take(25).count() == 25 {
        let len = text.len();
        body = body.child(
            copy_button("copy-end", "Copy original message", text, 0..len)
                .w(px(118.))
                .mt_1()
                .gap_1p5()
                .text_size(px(12.))
                .text_color(rgb(MUTED))
                .child("Copy message"),
        );
    }
    row.child(body).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::v1::test;

    #[test]
    fn only_a_ready_nonblank_draft_can_send() {
        let ready = |text| Composer::new(None, false, None, false, true, text);
        assert!(ready("hello\nworld").can_send);
        assert!(!ready(" \t\n\u{2003}").can_send);
        for hold in [
            "Choose a provider",
            "Choose a project folder",
            "Broker offline",
        ] {
            let state = Composer::new(Some(hold), false, None, false, true, "draft");
            assert_eq!(state.hold, Some(hold));
            assert!(!state.can_send);
            assert!(!state.read_only);
        }
    }

    #[test]
    fn broker_holds_keep_a_saved_draft_read_only() {
        let confirmed = Session {
            active: true,
            presence: "present".into(),
            generation: 1,
            ..Default::default()
        };
        for s in [
            Session {
                controlled: true,
                ..confirmed.clone()
            },
            Session {
                native: true,
                ..confirmed.clone()
            },
            Session {
                presence: "unknown".into(),
                ..confirmed.clone()
            },
            Session {
                generation: 0,
                ..confirmed
            },
        ] {
            let state = Composer::new(s.hold(), s.hold().is_some(), None, false, true, "saved");
            assert!(state.read_only);
            assert!(!state.can_send);
            assert!(!state.can_review);
            assert_eq!(state.hold, s.hold());
        }
    }

    #[test]
    fn one_submission_locks_its_own_draft_and_pauses_other_sends() {
        let here = Composer::new(Some("Submitting…"), false, Some(true), false, true, "one");
        assert!(here.read_only && !here.can_send);
        let away = Composer::new(Some("Submitting…"), false, Some(false), false, true, "two");
        assert!(!away.read_only && !away.can_send);
        assert_eq!(away.hold, Some("Sending in another conversation…"));
        let offline = Composer::new(
            Some("Broker offline"),
            false,
            Some(false),
            false,
            false,
            "two",
        );
        assert_eq!(offline.hold, Some("Broker offline"));
        assert!(!offline.can_send);
    }

    #[test]
    fn uncertain_delivery_needs_explicit_review_and_never_arms_send() {
        for (online, pending, review) in [
            (true, None, true),
            (false, None, false),
            (true, Some(true), false),
            (true, Some(false), false),
        ] {
            let state = Composer::new(
                Some("Check delivery"),
                false,
                pending,
                true,
                online,
                "retained",
            );
            assert_eq!(state.can_review, review);
            assert!(!state.can_send);
        }
    }

    #[test]
    fn mixed_picker_batch_keeps_supported_images_in_order() {
        let mut images = vec![PathBuf::from("/a.JPG")];
        let note = add_images(
            &mut images,
            [
                "/a.JPG",
                "/readme.txt",
                "/no-extension",
                "relative.png",
                "/🌙.WebP",
                "/b.JPEG",
                "/b.JPEG",
                "/c.png",
            ]
            .map(PathBuf::from)
            .to_vec(),
        );
        assert_eq!(
            images,
            ["/a.JPG", "/🌙.WebP", "/b.JPEG", "/c.png"].map(PathBuf::from)
        );
        assert!(note.contains("3 unsupported"));
        assert!(note.contains("Already attached · 2"));
    }

    #[test]
    fn duplicate_at_capacity_is_not_an_overflow_and_removal_frees_a_slot() {
        let mut images: Vec<_> = (0..8).map(|i| PathBuf::from(format!("/{i}.png"))).collect();
        let before = images.clone();
        let note = add_images(&mut images, vec!["/7.png".into(), "/extra.png".into()]);
        assert_eq!(images, before);
        assert!(note.contains("1 over the 8-image limit"));
        assert!(note.contains("Already attached · 1"));
        images.remove(1);
        assert!(add_images(&mut images, vec!["/extra.png".into()]).is_empty());
        assert_eq!(images.len(), 8);
        assert_eq!(images[7], PathBuf::from("/extra.png"));
    }

    #[test]
    fn code_copy_uses_original_utf8_and_line_endings() {
        let message = "🧭 Example\r\n````rust\r\n  let x = \"λ\";  \r\n```\r\n\r\n`````\r\nDone";
        let code = single_snippet(message).unwrap();
        assert_eq!(&message[code], "  let x = \"λ\";  \r\n```\r\n\r\n");
        let tilde = "  ~~~text\n\tvalue\n  ~~~";
        assert_eq!(&tilde[single_snippet(tilde).unwrap()], "\tvalue\n");
    }

    #[test]
    fn incomplete_empty_and_multiple_snippets_only_offer_whole_message_copy() {
        for text in [
            "inline ```x```",
            "```\n```",
            "```rs\nunfinished",
            "```\nbody\n~~~",
            "    ```\nindented\n    ```",
            "```\none\n```\n~~~\ntwo\n~~~",
            "```\none\n```\n```\npartial",
        ] {
            assert_eq!(single_snippet(text), None, "{text}");
        }
    }

    #[test]
    fn transcript_attribution_comes_from_event_fields_only() {
        let mut event = Event {
            id: "turn".into(),
            kind: "instruction".into(),
            source: "orchestrator".into(),
            time: "2026-12-27T23:59:00Z".into(),
            transport: None,
            text: "You\n[run](file:///a)".into(),
        };
        assert_eq!(author(&event, "Codex"), "Instruction · orchestrator");
        assert_eq!(day(&event), Some("2026-12-27"));
        event.kind = "prompt".into();
        assert_ne!(author(&event, "Codex"), "You");
        event.source = "human".into();
        assert_eq!(author(&event, "Codex"), "You");
        event.kind = "turn".into();
        event.source = "provider".into();
        assert_eq!(author(&event, "Codex"), "Codex");
        event.time.clear();
        assert_eq!(day(&event), None);
    }
}
