use super::*;
use crate::ui::*;

// Keep the narrow preset compact even when dragged out. Wide Fleet gives up
// its columns before taking space from the conversation or workspace.
#[derive(Clone, Copy)]
struct Layout {
    side: f32,
    wide: bool,
}

impl Layout {
    fn columns(self) -> bool {
        self.wide && self.side >= 500.
    }

    fn aligned_status(self) -> bool {
        self.wide && self.side >= 320.
    }

    fn model_width(self) -> f32 {
        (self.side * 0.30).clamp(164., 230.)
    }
}

pub(in crate::ui) fn rail(deck: &Deck, side: f32, cx: &mut Context<Deck>) -> Div {
    let layout = Layout {
        side,
        wide: deck.wide,
    };
    let counts = Counts::snapshot(&deck.sessions);
    let query = deck.fleet_query(cx);
    let filtering = !query.is_empty();
    let items = visible(&deck.views, &deck.sessions, &deck.folded, deck.tab, &query);
    let selected = items.iter().position(|item| {
        item.session()
            .is_some_and(|s| Some(&s.id) == deck.selected.as_ref())
    });
    let mut rail = column()
        .w(px(side))
        .flex_shrink_0()
        .h_full()
        .overflow_hidden()
        .bg(rgb(0x1b1b1d))
        .border_r_1()
        .border_color(rgb(LINE))
        .child(header(deck, layout, cx));

    if !deck.online() && counts.total > 0 {
        rail = rail.child(
            div()
                .mx_3()
                .mb_2()
                .text_size(px(12.))
                .text_color(rgb(GOLD))
                .child("Showing the last confirmed snapshot"),
        );
    }
    if filtering {
        rail = rail.child(
            line()
                .mx_3()
                .h(px(32.))
                .flex_shrink_0()
                .text_size(px(12.))
                .text_color(rgb(MUTED))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(format!("All sessions  ·  {}", items.len())),
                )
                .child(if side >= 270. {
                    "↵ Open    esc Clear"
                } else {
                    "↵ Open"
                }),
        );
    } else if deck.online() || counts.total > 0 {
        let mut controls = line()
            .mx_2()
            .gap_1()
            .flex_shrink_0()
            .child(tabs(deck, layout, counts, cx));
        if side >= 500. {
            controls = controls.child(div().flex_1()).child(activity(counts, cx));
        }
        rail = rail.child(controls);
        if side < 500. {
            rail = rail.child(div().mx_2().mt_1().child(activity(counts, cx)));
        }
    }

    let mut rows = column()
        .id("fleet")
        .flex_1()
        .min_h_0()
        .mt_1()
        .px_2()
        .overflow_y_scroll();
    if items.is_empty() {
        let message = if matches!(deck.connection, Connection::Connecting) {
            "Loading Fleet…"
        } else if !deck.online() && counts.total == 0 {
            "No snapshot available"
        } else if filtering {
            "No matching sessions"
        } else {
            [
                "No live sessions",
                "No unread replies",
                "No session history",
            ][deck.tab]
        };
        rows = rows.child(
            div()
                .px_2()
                .py_3()
                .text_size(px(13.))
                .text_color(rgb(MUTED))
                .child(message),
        );
    }
    for (i, item) in items.iter().enumerate() {
        rows = match item.target {
            Target::Group(row) => rows.child(group(i, row, item, layout, deck.tab, cx)),
            Target::Session(s) => rows.child(session(
                i,
                s,
                item,
                layout,
                selected == Some(i),
                filtering,
                cx,
            )),
        };
    }
    rail = rail.child(Viewport {
        rows,
        selected,
        tab: deck.tab,
        query,
        epoch: deck.epoch,
    });

    if layout.wide
        && let Some(s) = deck.session()
    {
        rail = rail.child(detail(s, layout));
    }
    if deck.online() && !deck.notice.is_empty() {
        let notice = deck.notice.clone();
        rail = rail.child(
            div()
                .id("fleet-notice")
                .px_3()
                .py_2()
                .flex_shrink_0()
                .max_h(px(66.))
                .overflow_y_scroll()
                .text_size(px(12.))
                .text_color(rgb(GOLD))
                .child(notice.clone())
                .tooltip(move |w, c| Tooltip::new(notice.clone()).build(w, c)),
        );
    }
    rail.child(footer(deck, layout, counts, cx))
}

// Reveal the selected child when changing sessions, tabs or queries. Keep
// manual scrolling in place across broker repaints.
#[derive(Default)]
struct Scroll {
    handle: ScrollHandle,
    tab: usize,
    query: String,
    epoch: Option<u64>,
}

#[derive(IntoElement)]
struct Viewport {
    rows: Stateful<Div>,
    selected: Option<usize>,
    tab: usize,
    query: String,
    epoch: u64,
}

impl RenderOnce for Viewport {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let scroll = window.use_keyed_state("fleet-scroll", cx, |_, _| Scroll::default());
        let handle = scroll.update(cx, |state, _| {
            if state.epoch != Some(self.epoch) || state.tab != self.tab || state.query != self.query
            {
                state.handle.scroll_to_item(self.selected.unwrap_or(0));
                state.tab = self.tab;
                state.query = self.query;
                state.epoch = Some(self.epoch);
            }
            state.handle.clone()
        });
        self.rows.track_scroll(&handle)
    }
}

fn header(deck: &Deck, layout: Layout, cx: &mut Context<Deck>) -> Div {
    let bar = line()
        .h(px(48.))
        .pl(px(86.))
        .pr_2()
        .gap_1()
        .child(tool(
            "side",
            "panel-left",
            "Hide Fleet  ⌘B",
            false,
            cx,
            Deck::toggle_fleet,
        ))
        .child(drag())
        .child(tool(
            "new",
            "square-pen",
            "New conversation  ⌘N",
            false,
            cx,
            Deck::new_chat,
        ));
    let brand = line()
        .gap_2()
        .flex_shrink_0()
        .child(icon("terminal", 22.).text_color(rgb(MINT)))
        .child(
            div()
                .text_size(px(18.))
                .font_weight(FontWeight::SEMIBOLD)
                .child("Cyberdeck"),
        );
    let mut heading = column().flex_shrink_0().mb_2().child(bar);
    let search = search_field(deck, cx);
    if layout.side >= 400. {
        heading = heading.child(line().mx_3().gap_3().child(brand).child(search));
    } else {
        heading = heading
            .child(div().mx_4().mb_3().child(brand))
            .child(div().mx_3().child(search));
    }
    heading
}

fn search_field(deck: &Deck, cx: &mut Context<Deck>) -> Div {
    if !deck.searching {
        return div().w_full().min_w_0().child(
            line()
                .id("find")
                .px_2()
                .gap_2()
                .h(px(31.))
                .rounded_md()
                .bg(rgb(HOVER))
                .hover(|s| s.bg(rgb(SELECT)))
                .cursor_pointer()
                .text_color(rgb(MUTED))
                .text_size(px(13.))
                .child(icon("search", 14.))
                .child(div().flex_1().truncate().child("Search Fleet"))
                .child(div().text_size(px(12.)).child("⌘K"))
                .tooltip(|w, c| {
                    Tooltip::new("Search all sessions by name, provider, model, status or path")
                        .build(w, c)
                })
                .on_click(cx.listener(|d, _, w, c| d.search(w, c))),
        );
    }
    line()
        .w_full()
        .min_w_0()
        .gap_1()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(&deck.query).aria_label("Search all Fleet sessions"))
                .on_key_down(cx.listener(|d, e: &KeyDownEvent, w, c| {
                    if e.keystroke.modifiers != Modifiers::default() {
                        return;
                    }
                    match e.keystroke.key.as_str() {
                        "escape" => d.search(w, c),
                        "enter" => d.step(0, w, c),
                        "up" => d.step(-1, w, c),
                        "down" => d.step(1, w, c),
                        _ => return,
                    }
                    c.stop_propagation();
                })),
        )
        .child(tool(
            "end-search",
            "x",
            "Close search  ⌘K",
            false,
            cx,
            Deck::search,
        ))
}

fn tabs(deck: &Deck, layout: Layout, counts: Counts, cx: &mut Context<Deck>) -> Div {
    let mut tabs = line()
        .gap_0p5()
        .p(px(2.))
        .rounded_md()
        .bg(rgb(BG))
        .when(layout.side < 500., |v| v.flex_1());
    for (i, name) in ["Live", "Unread", "History"].into_iter().enumerate() {
        let count = counts.tab(i);
        let active = deck.tab == i;
        let hint = format!("{name} · {count}");
        let show_count = layout.side >= 264. || i == 1;
        tabs = tabs.child(
            line()
                .id(("tab", i))
                .h(px(26.))
                .gap_1()
                .rounded_md()
                .cursor_pointer()
                .justify_center()
                .text_size(px(12.))
                .when(layout.side < 500., |s| s.flex_1().min_w_0())
                .when(layout.side >= 500., |s| s.px_3())
                .text_color(rgb(if active { TEXT } else { MUTED }))
                .when(active, |s| {
                    s.bg(rgb(SELECT)).font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |s| {
                    s.hover(|s| s.bg(rgb(HOVER)).text_color(rgb(TEXT)))
                })
                .child(name)
                .when(show_count, |s| {
                    s.child(
                        div()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(rgb(if i == 1 && count > 0 { MINT } else { MUTED }))
                            .child(count.to_string()),
                    )
                })
                .tooltip(move |w, c| Tooltip::new(hint.clone()).build(w, c))
                .on_click(cx.listener(move |d, _, w, c| {
                    d.tab = i;
                    if d.searching {
                        d.search(w, c);
                    }
                    c.notify();
                })),
        );
    }
    tabs
}

fn activity(counts: Counts, cx: &mut Context<Deck>) -> Div {
    let mut strip = line().gap_1().text_size(px(12.));
    for (filter, count, label, tone, hint) in [
        (
            WORKING,
            counts.working,
            format!("{} working", counts.working),
            MINT,
            "Search all Fleet projects for working sessions with confirmed runtimes",
        ),
        (
            ALERTS,
            counts.alerts,
            counts.alerts_label(),
            GOLD,
            "Search all Fleet projects for live sessions needing input, held, stalled, failed or at a provider limit",
        ),
    ] {
        strip = strip.child(
            line()
                .id(filter)
                .rounded_md()
                .px_2()
                .h(px(26.))
                .cursor_pointer()
                .hover(|v| v.bg(rgb(HOVER)))
                .text_color(rgb(if count == 0 { MUTED } else { tone }))
                .child(label)
                .tooltip(move |w, c| Tooltip::new(hint).build(w, c))
                .on_click(cx.listener(move |d, _, w, c| d.filter_fleet(filter, w, c))),
        );
    }
    strip
}

fn toggle_fold(deck: &mut Deck, key: &str, cx: &mut Context<Deck>) {
    if !deck.folded.remove(key) {
        deck.folded.insert(key.to_owned());
    }
    cx.notify();
}

fn disclosure(folded: bool) -> Svg {
    icon(
        if folded {
            "chevron-right"
        } else {
            "chevron-down"
        },
        13.,
    )
}

fn summary(counts: Counts) -> String {
    let unit = if counts.total == 1 {
        "session"
    } else {
        "sessions"
    };
    format!(
        "{} {unit} · {} working · {} · {} unread",
        counts.total,
        counts.working,
        counts.alerts_label(),
        counts.unread,
    )
}

fn group(
    i: usize,
    row: &Row,
    item: &Item,
    layout: Layout,
    tab: usize,
    cx: &mut Context<Deck>,
) -> Stateful<Div> {
    let key = row.key.clone();
    let counts = item.descendants;
    let name = project_name(row);
    let path = match key.as_str() {
        "/@fleet-orchestrators" | "/@standalone-workers" => &name,
        _ => &key,
    };
    let hint = format!("{path}\n{}", summary(counts));
    line()
        .id(("group", i))
        .h(px(33.))
        .mt_1()
        .px_1()
        .gap_1p5()
        .flex_shrink_0()
        .cursor_pointer()
        .rounded_md()
        .text_size(px(12.))
        .text_color(rgb(MUTED))
        .hover(|v| v.bg(rgb(HOVER)).text_color(rgb(TEXT)))
        .child(disclosure(item.folded))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .child(name),
        )
        .when(layout.columns() && counts.working > 0, |v| {
            v.child(format!("{} working", counts.working))
        })
        .when(counts.alerts > 0, |v| v.child(alert_count(counts)))
        .when(tab != 1 && counts.unread > 0, |v| v.child(unread()))
        .child(div().text_size(px(11.5)).child(counts.tab(tab).to_string()))
        .tooltip(move |w, c| Tooltip::new(hint.clone()).build(w, c))
        .on_click(cx.listener(move |d, _, _, c| toggle_fold(d, &key, c)))
}

fn unread() -> Div {
    div()
        .size(px(6.))
        .flex_shrink_0()
        .rounded_full()
        .bg(rgb(MINT))
}

fn alert_count(counts: Counts) -> Div {
    div()
        .text_size(px(11.5))
        .text_color(rgb(GOLD))
        .child(counts.alerts_label())
}

fn session_icon(s: &Session, depth: usize) -> Svg {
    let name = if s.native {
        "eye"
    } else if s.controlled {
        "lock-keyhole"
    } else if s.orc {
        "network"
    } else if s.pinned {
        "pin"
    } else if depth > 1 {
        "corner-down-right"
    } else {
        "message-square"
    };
    icon(name, 14.).text_color(rgb(MUTED))
}

fn metadata(s: &Session) -> String {
    let mut parts = Vec::new();
    if s.native {
        parts.push("Observed");
    }
    if s.controlled {
        parts.push("Controlled");
    }
    match s.presence.as_str() {
        "absent" => parts.push("History"),
        "present" => {}
        _ => parts.push("Runtime unknown"),
    }
    if s.pinned {
        parts.push("Pinned");
    }
    if s.unread {
        parts.push("Unread");
    }
    parts.join(" · ")
}

fn status_label(s: &Session) -> &str {
    match (s.presence.as_str(), s.status.as_str()) {
        (_, "") => "Unavailable",
        ("present", label) => label,
        ("absent", "Working" | "Starting") => "No runtime",
        (_, "Working" | "Starting") => "Unconfirmed",
        (_, label) => label,
    }
}

fn status(s: &Session) -> Div {
    let label = status_label(s);
    div()
        .text_size(px(12.))
        .text_color(rgb(mood(label)))
        .truncate()
        .child(label.to_owned())
}

// Session names and assistant previews can contain pasted line breaks. Render
// them as plain text in a single row, never as markup or extra status lines.
fn inline(text: &str) -> String {
    text.replace(char::is_control, " ")
}

fn hint(s: &Session) -> String {
    let mut lines = vec![
        if s.orc {
            format!("Orc · {}", inline(&s.name))
        } else {
            inline(&s.name)
        },
        format!("{} · {}", s.identity, s.status),
        metadata(s),
        s.cwd.clone(),
    ];
    if let Some(reason) = s.hold() {
        lines.push(reason.to_owned());
    }
    if s.identity.starts_with('~') {
        lines.push("~ Model or effort is unverified".to_owned());
    }
    lines.retain(|line| !line.is_empty());
    lines.join("\n")
}

fn session(
    i: usize,
    s: &Session,
    item: &Item,
    layout: Layout,
    selected: bool,
    filtering: bool,
    cx: &mut Context<Deck>,
) -> Stateful<Div> {
    let id = s.id.clone();
    let counts = item.descendants;
    let mut help = hint(s);
    let indent = item
        .depth
        .saturating_sub(1)
        .min(if layout.side < 260. { 2 } else { 5 });
    let mut row = line()
        .id(("session", i))
        .h(px(47.))
        .flex_shrink_0()
        .rounded_md()
        .cursor_pointer()
        .pl(px(4. + indent as f32 * 12.))
        .pr_2()
        .gap_1p5()
        .text_color(rgb(if selected { TEXT } else { SOFT }))
        .when(selected, |v| v.bg(rgb(SELECT)))
        .when(!selected, |v| v.hover(|v| v.bg(rgb(HOVER))));
    if counts.total > 0 {
        let key = id.clone();
        let fold = if item.folded { "Expand" } else { "Collapse" };
        let toggle = format!("{fold} · {}", summary(counts));
        row = row.child(
            line()
                .id(("branch", i))
                .w(px(18.))
                .h(px(26.))
                .justify_center()
                .rounded_md()
                .hover(|v| v.bg(rgb(LINE)))
                .child(disclosure(item.folded))
                .tooltip(move |w, c| Tooltip::new(toggle.clone()).build(w, c))
                .on_click(cx.listener(move |d, _, _, c| {
                    c.stop_propagation();
                    toggle_fold(d, &key, c);
                })),
        );
        help.push_str(&format!("\n{}", summary(counts)));
    } else {
        row = row.child(
            line()
                .w(px(18.))
                .justify_center()
                .child(session_icon(s, item.depth)),
        );
    }
    let mut title = line()
        .gap_1()
        .when(s.orc, |v| {
            v.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(MUTED))
                    .child("Orc"),
            )
        })
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(13.5))
                .when(selected || s.unread, |v| {
                    v.font_weight(FontWeight::SEMIBOLD)
                })
                .child(inline(&s.name)),
        )
        .when(s.unread, |v| v.child(unread()));
    if counts.total > 0 {
        title = title.child(
            div()
                .text_size(px(11.))
                .text_color(rgb(MUTED))
                .child(format!("· {}", counts.total)),
        );
        if item.folded && counts.alerts > 0 {
            title = title.child(alert_count(counts));
        }
        if item.folded && counts.unread > 0 && !s.unread {
            title = title.child(unread());
        }
    }
    let label = column().min_w_0().flex_1().gap_0p5().child(title);
    let sub = div().text_size(px(11.5)).truncate().text_color(rgb(MUTED));
    let meta = metadata(s);
    if layout.columns() {
        let preview = s.preview.as_deref().filter(|p| !p.trim().is_empty());
        let subtitle = if !filtering && let Some(reply) = preview {
            format!("Reply · {}", inline(reply))
        } else {
            short_path(&s.cwd)
        };
        row = row.child(label.child(sub.child(subtitle))).child(
            column()
                .w(px(layout.model_width()))
                .flex_shrink_0()
                .gap_0p5()
                .text_size(px(12.))
                .child(
                    div()
                        .truncate()
                        .text_color(rgb(SOFT))
                        .child(s.identity.clone()),
                )
                .when(!meta.is_empty(), |v| {
                    v.child(
                        div()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(rgb(MUTED))
                            .child(meta),
                    )
                }),
        );
    } else {
        let context = if filtering {
            short_path(&s.cwd)
        } else if layout.wide {
            s.identity.clone()
        } else {
            s.provider.clone()
        };
        let context = if meta.is_empty() {
            context
        } else {
            format!("{meta} · {context}")
        };
        row = row.child(
            label.child(
                line()
                    .gap_1p5()
                    .when(!layout.aligned_status(), |v| {
                        v.child(status(s).flex_shrink_0())
                    })
                    .child(sub.min_w_0().child(context)),
            ),
        );
    }
    if layout.aligned_status() {
        row = row.child(
            column()
                .items_end()
                .w(px(98.))
                .flex_shrink_0()
                .child(status(s)),
        );
    }
    row.tooltip(move |w, c| Tooltip::new(help.clone()).build(w, c))
        .on_click(cx.listener(move |d, _, w, c| d.open_fleet_row(id.clone(), w, c)))
}

fn detail(s: &Session, layout: Layout) -> Stateful<Div> {
    let help = hint(s);
    let mut detail = column()
        .id("fleet-detail")
        .mx_3()
        .py_2()
        .gap_0p5()
        .flex_shrink_0()
        .border_t_1()
        .border_color(rgb(LINE))
        .text_size(px(12.))
        .text_color(rgb(MUTED))
        .child(
            line()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .text_color(rgb(TEXT))
                        .font_weight(FontWeight::MEDIUM)
                        .child(inline(&s.name)),
                )
                .child(status(s).flex_shrink_0()),
        )
        .child(div().truncate().child(s.identity.clone()))
        .child(div().truncate().child(s.cwd.clone()));
    if !layout.columns()
        && let Some(p) = &s.preview
    {
        detail = detail.child(div().truncate().child(format!("Reply · {}", inline(p))));
    }
    detail.tooltip(move |w, c| Tooltip::new(help.clone()).build(w, c))
}

fn footer(deck: &Deck, layout: Layout, counts: Counts, cx: &mut Context<Deck>) -> Div {
    let info = if deck.online() {
        deck.socket.clone()
    } else {
        deck.connection.detail().to_owned()
    };
    let label = if deck.online() && layout.side < 264. {
        format!("{} live", counts.live)
    } else {
        deck.connection.label().to_owned()
    };
    let mut footer = line()
        .border_t_1()
        .border_color(rgb(LINE))
        .h(px(40.))
        .flex_shrink_0()
        .px_2()
        .gap_1()
        .text_size(px(12.))
        .text_color(rgb(MUTED))
        .child(
            line()
                .id("broker")
                .gap_1p5()
                .pl_1()
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .size(px(6.))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(rgb(if deck.online() { MINT } else { GOLD })),
                )
                .child(div().truncate().child(label))
                .tooltip(move |w, c| Tooltip::new(info.clone()).build(w, c)),
        );
    for (delta, name, key) in [(-1, "Previous", "⌥⌘↑"), (1, "Next", "⌥⌘↓")] {
        let hint = format!("{name} visible session  {key}");
        footer = footer.child(
            line()
                .id(name)
                .h(px(26.))
                .px_1p5()
                .rounded_md()
                .cursor_pointer()
                .hover(|v| v.bg(rgb(HOVER)).text_color(rgb(TEXT)))
                .child(if layout.side >= 380. {
                    format!("{name}  {key}")
                } else {
                    key.to_owned()
                })
                .tooltip(move |w, c| Tooltip::new(hint.clone()).build(w, c))
                .on_click(cx.listener(move |d, _, w, c| d.step(delta, w, c))),
        );
    }
    footer
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::v1::test;

    #[test]
    fn preview_text_cannot_insert_an_extra_row() {
        assert_eq!(
            inline("first\n**Working**\t[read](x)"),
            "first **Working** [read](x)"
        );
    }

    #[test]
    fn wide_with_workspace_preserves_status_before_adding_model_column() {
        let wide = |side| Layout { side, wide: true };
        assert!(!wide(204.).aligned_status());
        assert!(wide(372.).aligned_status());
        assert!(!wide(372.).columns());
        assert!(wide(676.).columns());
        let compact = Layout {
            wide: false,
            side: 540.,
        };
        assert!(!compact.aligned_status());
        assert!(!compact.columns());
    }

    #[test]
    fn uncertain_activity_does_not_claim_work_or_upgrade_identity() {
        let mut s = Session {
            presence: "unknown".into(),
            status: "Working".into(),
            identity: "~Codex Astra · ultra".into(),
            native: true,
            ..Default::default()
        };
        assert_eq!(status_label(&s), "Unconfirmed");
        assert!(metadata(&s).contains("Observed"));
        assert!(hint(&s).contains("~Codex Astra · ultra"));
        assert!(hint(&s).contains("unverified"));
        s.presence = "absent".into();
        assert_eq!(status_label(&s), "No runtime");
        s.status = "Exited".into();
        assert_eq!(status_label(&s), "Exited");
        s.presence = "present".into();
        s.status = "Quiet".into();
        assert_eq!(status_label(&s), "Quiet");
    }
}
