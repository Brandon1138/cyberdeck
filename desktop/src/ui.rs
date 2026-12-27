use super::*;
use gpui_component::{
    input::{Input, Textarea},
    text::TextView,
    tooltip::Tooltip,
};
use workspace::basename;

pub const BG: u32 = 0x121214;
pub const TEXT: u32 = 0xf0f0f2;
pub const SOFT: u32 = 0xcdcdd1;
pub const MUTED: u32 = 0x99999f;
pub const LINE: u32 = 0x2b2b2f;
pub const HOVER: u32 = 0x29292c;
pub const SELECT: u32 = 0x343438;
const MINT: u32 = 0x82e6bc;
const GOLD: u32 = 0xf4c082;
pub fn line() -> Div {
    div().flex().items_center()
}
pub fn column() -> Div {
    div().flex().flex_col()
}
pub fn bar() -> Div {
    line()
        .h(px(52.))
        .px_3()
        .gap_1()
        .flex_shrink_0()
        .border_b_1()
        .border_color(rgb(LINE))
}
pub fn icon(name: &str, size: f32) -> Svg {
    svg()
        .path(format!("icons/{name}.svg"))
        .size(px(size))
        .flex_shrink_0()
        .text_color(rgb(SOFT))
}
pub fn tool(
    id: &'static str,
    image: &'static str,
    hint: &'static str,
    active: bool,
    cx: &mut Context<Deck>,
    f: impl Fn(&mut Deck, &mut Window, &mut Context<Deck>) + 'static,
) -> Stateful<Div> {
    line()
        .id(id)
        .size(px(31.))
        .justify_center()
        .rounded_md()
        .cursor_pointer()
        .text_color(rgb(if active { TEXT } else { SOFT }))
        .when(active, |s| s.bg(rgb(SELECT)))
        .hover(|s| s.bg(rgb(HOVER)).text_color(rgb(TEXT)))
        .child(icon(image, 17.))
        .tooltip(move |w, c| Tooltip::new(hint).build(w, c))
        .on_click(cx.listener(move |d, e: &ClickEvent, w, c| {
            let _ = e;
            f(d, w, c);
            c.notify();
        }))
}
fn chip(id: &'static str, label: impl Into<SharedString>) -> Stateful<Div> {
    line()
        .id(id)
        .rounded_md()
        .cursor_pointer()
        .gap_1()
        .px_2()
        .py_1()
        .text_size(px(12.))
        .text_color(rgb(SOFT))
        .bg(rgb(HOVER))
        .hover(|s| s.bg(rgb(SELECT)))
        .child(label.into())
}
fn mood(status: &str) -> u32 {
    match status {
        "Working" | "Starting" => MINT,
        "Needs you" | "Message held" | "Stalled" => GOLD,
        "Failed" | "Provider limit" => 0xff918d,
        _ => MUTED,
    }
}
fn drag() -> Div {
    div()
        .flex_1()
        .h_full()
        .on_mouse_down(MouseButton::Left, |e, w, _| {
            if e.click_count == 2 {
                w.zoom_window()
            } else {
                w.start_window_move()
            }
        })
}

impl Deck {
    pub(crate) fn layout(
        &mut self,
        wide: bool,
        files: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.wide = wide;
        self.sidebar = true;
        if self.files != files {
            self.toggle_files(w, cx);
        }
        self.transcript.remeasure();
        cx.notify();
    }
    pub(crate) fn new_chat(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.select(None, w, cx);
        self.draft.update(cx, |v, cx| v.focus(w, cx));
    }
    fn search(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.sidebar = true;
        self.searching = !self.searching;
        if self.searching {
            self.query.update(cx, |q, cx| q.focus(w, cx));
        } else {
            self.query.update(cx, |q, cx| q.set_value("", w, cx));
        }
        cx.notify();
    }
    fn visible(&self, cx: &App) -> Vec<Row> {
        let q = self.query.read(cx).value().trim().to_lowercase();
        if self.searching && !q.is_empty() {
            return self
                .sessions
                .values()
                .filter(|s| {
                    format!("{} {} {}", s.name, s.cwd, s.provider)
                        .to_lowercase()
                        .contains(&q)
                })
                .map(|s| Row {
                    key: s.id.clone(),
                    label: None,
                    depth: 1,
                })
                .collect();
        }
        let mut hidden = false;
        self.views[self.tab]
            .iter()
            .filter(|r| {
                if r.depth == 0 {
                    hidden = self.folded.contains(&r.key);
                    true
                } else {
                    !hidden
                }
            })
            .cloned()
            .collect()
    }
    fn step(&mut self, delta: isize, w: &mut Window, cx: &mut Context<Self>) {
        let rows: Vec<_> = self
            .visible(cx)
            .into_iter()
            .filter(|r| r.depth > 0)
            .collect();
        if rows.is_empty() {
            return;
        }
        let current = rows.iter().position(|r| r.key == self.key());
        let next = current
            .map(|i| (i as isize + delta).rem_euclid(rows.len() as isize) as usize)
            .unwrap_or_default();
        self.select(Some(rows[next].key.clone()), w, cx);
    }
    fn rail(&mut self, side: f32, cx: &mut Context<Self>) -> Div {
        let roomy = self.wide && side >= 328.;
        let mut rail = column()
            .w(px(side))
            .flex_shrink_0()
            .h_full()
            .bg(rgb(0x1b1b1d))
            .border_r_1()
            .border_color(rgb(LINE))
            .child(
                line()
                    .h(px(52.))
                    .flex_shrink_0()
                    .pl(px(90.))
                    .pr_3()
                    .gap_1()
                    .child(tool(
                        "side",
                        "panel-left",
                        "Toggle Fleet  ⌘B",
                        false,
                        cx,
                        |d, _, _| d.sidebar = false,
                    ))
                    .child(drag())
                    .child(tool(
                        "find",
                        "search",
                        "Search Fleet  ⌘K",
                        self.searching,
                        cx,
                        Self::search,
                    ))
                    .child(tool(
                        "new",
                        "square-pen",
                        "New conversation  ⌘N",
                        false,
                        cx,
                        Self::new_chat,
                    )),
            )
            .child(
                line()
                    .mx_4()
                    .mt_2()
                    .mb_4()
                    .gap_2()
                    .child(
                        div()
                            .text_color(rgb(MINT))
                            .child(icon("terminal", 22.).text_color(rgb(MINT))),
                    )
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Cyberdeck"),
                    )
                    .child(div().flex_1())
                    .when(roomy, |s| {
                        s.child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgb(MUTED))
                                .child(format!(
                                    "{} live   ·   {} working",
                                    self.sessions
                                        .values()
                                        .filter(|s| s.presence == "present")
                                        .count(),
                                    self.sessions
                                        .values()
                                        .filter(|s| s.status == "Working")
                                        .count()
                                )),
                        )
                    }),
            );
        if self.searching {
            rail = rail.child(
                div()
                    .mx_3()
                    .mb_2()
                    .child(Input::new(&self.query).aria_label("Search Fleet")),
            );
        }
        let mut tabs = line().gap_1().mx_2().mb_3().text_size(px(12.));
        for (i, label) in ["Live", "Unread", "History"].into_iter().enumerate() {
            tabs = tabs.child(
                line()
                    .id(("tab", i))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(rgb(if self.tab == i { TEXT } else { MUTED }))
                    .when(self.tab == i, |s| s.bg(rgb(SELECT)))
                    .hover(|s| s.bg(rgb(HOVER)))
                    .child(label)
                    .on_click(cx.listener(move |d, _, w, c| {
                        d.tab = i;
                        if d.searching {
                            d.search(w, c);
                        }
                        c.notify();
                    })),
            );
        }
        let rows = self.visible(cx);
        let mut list = column()
            .id("fleet")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2();
        if rows.is_empty() {
            list = list.child(div().p_3().text_color(rgb(MUTED)).text_size(px(13.)).child(
                if self.searching {
                    "No matches"
                } else {
                    ["No live sessions", "All caught up", "No archived sessions"][self.tab]
                },
            ));
        }
        for (index, r) in rows.into_iter().enumerate() {
            let id = r.key;
            if r.depth == 0 {
                let folded = self.folded.contains(&id);
                let name = match id.as_str() {
                    "/@fleet-orchestrators" => "Fleet Orcs".into(),
                    "/@standalone-workers" => "Standalone workers".into(),
                    _ => r
                        .label
                        .filter(|l| !l.starts_with('/'))
                        .unwrap_or_else(|| basename(std::path::Path::new(&id))),
                };
                list = list.child(
                    line()
                        .id(("group", index))
                        .px_2()
                        .py_1()
                        .mt_1()
                        .mb_1()
                        .gap_1p5()
                        .cursor_pointer()
                        .text_color(rgb(MUTED))
                        .hover(|s| s.text_color(rgb(TEXT)))
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(icon(
                            if folded {
                                "chevron-right"
                            } else {
                                "chevron-down"
                            },
                            13.,
                        ))
                        .child(div().truncate().child(name))
                        .on_click(cx.listener(move |d, _, _, c| {
                            if !d.folded.remove(&id) {
                                d.folded.insert(id.clone());
                            }
                            c.notify();
                        })),
                );
                continue;
            }
            let Some(s) = self.sessions.get(&id) else {
                continue;
            };
            let active = self.selected.as_ref() == Some(&id);
            let name = s.name.clone();
            let status = if s.controlled {
                format!("{} · open", s.status)
            } else {
                s.status.clone()
            };
            let hint = format!("{} · {}\n{}", s.name, s.identity, s.cwd);
            let glyph = if s.pinned {
                "pin"
            } else if s.orc {
                "network"
            } else if s.native {
                "eye"
            } else if r.depth > 1 {
                "corner-down-right"
            } else {
                "message-square"
            };
            let mut title = column()
                .min_w_0()
                .flex_1()
                .gap_0p5()
                .child(div().truncate().text_size(px(13.5)).child(name));
            if !roomy {
                title = title.child(
                    div()
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(rgb(mood(&s.status)))
                        .child(format!("{}  ·  {}", s.provider, status)),
                );
            }
            list = list.child(
                line()
                    .id(("session", index))
                    .gap_2()
                    .pr_2()
                    .pl(px(10. + (r.depth.min(5) - 1) as f32 * 14.))
                    .h(px(if roomy { 35. } else { 53. }))
                    .flex_shrink_0()
                    .rounded_lg()
                    .cursor_pointer()
                    .when(active, |v| v.bg(rgb(SELECT)))
                    .hover(|v| v.bg(rgb(HOVER)))
                    .text_color(rgb(if active { TEXT } else { SOFT }))
                    .child(
                        div()
                            .text_color(rgb(if s.unread { MINT } else { MUTED }))
                            .child(icon(glyph, 15.)),
                    )
                    .child(title)
                    .when(roomy, |v| {
                        v.child(
                            div()
                                .text_color(rgb(mood(&s.status)))
                                .text_size(px(12.))
                                .child(status),
                        )
                    })
                    .when(s.unread, |v| {
                        v.child(div().size(px(6.)).rounded_full().bg(rgb(MINT)))
                    })
                    .tooltip(move |w, c| Tooltip::new(hint.clone()).build(w, c))
                    .on_click(cx.listener(move |d, _, w, c| d.select(Some(id.clone()), w, c))),
            );
        }
        rail = rail.child(tabs).child(list);
        if self.wide
            && let Some(s) = self.session()
        {
            rail = rail.child(
                column()
                    .mx_4()
                    .py_3()
                    .gap_1()
                    .border_t_1()
                    .border_color(rgb(LINE))
                    .text_size(px(12.))
                    .text_color(rgb(MUTED))
                    .child(
                        div()
                            .truncate()
                            .text_color(rgb(TEXT))
                            .font_weight(FontWeight::MEDIUM)
                            .child(s.name.clone()),
                    )
                    .child(div().truncate().child(s.identity.clone()))
                    .child(div().truncate().child(s.cwd.clone()))
                    .when_some(s.preview.clone(), |d, p| d.child(div().truncate().child(p))),
            );
        }
        if self.online && !self.notice.is_empty() {
            rail = rail.child(
                div()
                    .px_4()
                    .py_2()
                    .text_size(px(11.5))
                    .text_color(rgb(GOLD))
                    .child(self.notice.clone()),
            );
        }
        let info = if self.online {
            self.socket.clone()
        } else {
            self.diagnostic.clone()
        };
        rail.child(
            line()
                .id("broker")
                .border_t_1()
                .border_color(rgb(LINE))
                .h(px(46.))
                .flex_shrink_0()
                .px_4()
                .gap_2()
                .child(div().size(px(7.)).rounded_full().bg(rgb(if self.online {
                    MINT
                } else {
                    GOLD
                })))
                .text_size(px(12.))
                .text_color(rgb(SOFT))
                .child(if self.online { "Connected" } else { "Offline" })
                .child(div().flex_1())
                .child(format!(
                    "{} live",
                    self.sessions
                        .values()
                        .filter(|s| s.presence == "present")
                        .count()
                ))
                .tooltip(move |w, c| Tooltip::new(info.clone()).build(w, c)),
        )
    }
}
impl Deck {
    fn choose(&mut self, images: bool, w: &mut Window, cx: &mut Context<Self>) {
        let ask = cx.prompt_for_paths(PathPromptOptions {
            files: images,
            directories: !images,
            multiple: images,
            prompt: Some(if images {
                "Add images".into()
            } else {
                "Choose folder".into()
            }),
        });
        cx.spawn_in(w, async move |view, cx| {
            if let Ok(Ok(Some(paths))) = ask.await {
                let _ = view.update_in(cx, |this, _, cx| {
                    if this.selected.is_some() {
                        return;
                    }
                    if images {
                        for path in paths {
                            let ext = path
                                .extension()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_lowercase();
                            if !matches!(ext.as_str(), "png" | "jpeg" | "jpg" | "webp")
                                || this.launch.images.len() >= 8
                            {
                                this.status = "Choose up to eight PNG, JPEG or WebP images.".into();
                                break;
                            }
                            if !this.launch.images.contains(&path) {
                                this.launch.images.push(path);
                            }
                        }
                    } else if let Some(path) = paths.first() {
                        this.launch.cwd = path.display().to_string();
                        this.sync_workspace(cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn launch_form(&self, cx: &mut Context<Self>) -> Div {
        let form = &self.launch;
        let mut providers = line().gap_1p5().flex_wrap();
        for (i, p) in self.providers.iter().cloned().enumerate() {
            let active = p.id == form.provider;
            providers = providers.child(
                line()
                    .id(("provider", i))
                    .px_2p5()
                    .py_1p5()
                    .rounded_lg()
                    .border_1()
                    .cursor_pointer()
                    .border_color(rgb(if active { MINT } else { LINE }))
                    .text_color(rgb(if active { MINT } else { SOFT }))
                    .hover(|s| s.bg(rgb(SELECT)))
                    .child(p.label)
                    .on_click(cx.listener(move |d, _, w, c| {
                        if d.launch.provider != p.id {
                            d.launch.provider = p.id.clone();
                            d.launch.effort.clear();
                            d.launch.write = false;
                            d.model.update(c, |m, c| m.set_value("", w, c));
                            d.launch.images.clear();
                            c.notify();
                        }
                    })),
            );
        }
        let folder = if form.cwd.is_empty() {
            "Choose project folder".into()
        } else {
            form.cwd.clone()
        };
        let effort = if form.effort.is_empty() {
            "Default effort".into()
        } else {
            format!("Effort · {}", form.effort)
        };
        column()
            .w_full()
            .max_w(px(580.))
            .gap_3()
            .text_size(px(13.))
            .child(
                div()
                    .text_size(px(24.))
                    .mb_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("New conversation"),
            )
            .child(
                line()
                    .id("choose")
                    .gap_2()
                    .cursor_pointer()
                    .py_2()
                    .text_color(rgb(SOFT))
                    .hover(|s| s.text_color(rgb(TEXT)))
                    .child(icon("folder-open", 17.))
                    .child(div().flex_1().truncate().child(folder))
                    .child(icon("chevron-down", 14.))
                    .on_click(cx.listener(|d, _, w, c| d.choose(false, w, c))),
            )
            .child(providers)
            .child(
                line()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.model).aria_label("Model identifier")),
                    )
                    .child(
                        chip("effort", effort)
                            .child(icon("chevrons-up-down", 13.))
                            .on_click(cx.listener(|d, _, _, c| {
                                let next = d
                                    .efforts
                                    .iter()
                                    .position(|e| *e == d.launch.effort)
                                    .map_or(0, |i| i + 1);
                                d.launch.effort = d.efforts.get(next).cloned().unwrap_or_default();
                                c.notify();
                            })),
                    ),
            )
            .child(
                line()
                    .gap_2()
                    .child(
                        chip(
                            "sandbox",
                            if form.write {
                                "Workspace write"
                            } else {
                                "Read only"
                            },
                        )
                        .child(icon("chevrons-up-down", 13.))
                        .on_click(cx.listener(|d, _, _, c| {
                            d.launch.write = !d.launch.write;
                            c.notify();
                        })),
                    )
                    .child(
                        div().text_color(rgb(MUTED)).child(
                            self.provider()
                                .map(|p| p.approval.clone())
                                .unwrap_or_default(),
                        ),
                    ),
            )
    }

    fn composer(&self, cx: &mut Context<Self>) -> Div {
        let hold = self.hold();
        let enabled = hold.is_none() && !self.draft.read(cx).value().trim().is_empty();
        let mut area = column().w_full().max_w(px(776.)).gap_2().mb_4();
        let mut top = line().gap_1().text_size(px(12.)).text_color(rgb(GOLD));
        if self.uncertain.contains(&self.key()) {
            top = top.child(
                chip("reviewed", "I've reviewed delivery").on_click(cx.listener(|d, _, _, c| {
                    d.uncertain.remove(&d.key());
                    d.status.clear();
                    c.notify();
                })),
            );
        }
        if let Some(message) = hold {
            top = top.child(div().flex_1().child(message));
        } else if !self.status.is_empty() {
            let ok = self.status == "Submitted to broker";
            top = top.child(
                div()
                    .flex_1()
                    .max_h(px(68.))
                    .overflow_hidden()
                    .text_color(rgb(if ok { MUTED } else { GOLD }))
                    .child(self.status.clone()),
            );
        }
        if hold.is_some() || !self.status.is_empty() {
            area = area.child(top);
        }
        let mut input = column()
            .border_1()
            .border_color(rgb(0x404044))
            .bg(rgb(0x29292c))
            .rounded(px(20.))
            .px_3()
            .pt_2()
            .pb_2()
            .gap_1();
        if self.selected.is_none() && !self.launch.images.is_empty() {
            let mut photos = line().id("photos").overflow_x_scroll().gap_2().py_1();
            for (i, path) in self.launch.images.iter().cloned().enumerate() {
                photos = photos.child(
                    div()
                        .id(("photo", i))
                        .rounded_lg()
                        .size(px(72.))
                        .overflow_hidden()
                        .relative()
                        .flex_shrink_0()
                        .cursor_pointer()
                        .child(img(path).size_full().object_fit(ObjectFit::Cover))
                        .child(
                            div()
                                .absolute()
                                .top_1()
                                .right_1()
                                .bg(rgb(BG))
                                .rounded_full()
                                .p_1()
                                .child(icon("x", 12.)),
                        )
                        .on_click(cx.listener(move |d, _, _, c| {
                            if i < d.launch.images.len() {
                                d.launch.images.remove(i);
                            }
                            c.notify();
                        })),
                );
            }
            input = input.child(photos);
        }
        let mut controls = line().gap_2().text_size(px(12.)).text_color(rgb(SOFT));
        if self.selected.is_none() && self.provider().is_some_and(|p| p.images) {
            controls = controls.child(tool(
                "attach",
                "plus",
                "Add images to first prompt",
                false,
                cx,
                |d, w, c| d.choose(true, w, c),
            ));
        }
        let meta = self
            .session()
            .map(|s| s.identity.clone())
            .unwrap_or_else(|| self.provider().map(|p| p.label.clone()).unwrap_or_default());
        controls = controls.child(div().flex_1().truncate().child(meta)).child(
            line()
                .id("send")
                .justify_center()
                .rounded_full()
                .size(px(30.))
                .flex_shrink_0()
                .bg(rgb(if enabled { TEXT } else { 0x464649 }))
                .text_color(rgb(if enabled { BG } else { 0xa0a0a5 }))
                .when(enabled, |s| s.cursor_pointer().hover(|s| s.bg(rgb(MINT))))
                .child(icon("arrow-up", 18.).text_color(rgb(if enabled { BG } else { 0xbcbcc2 })))
                .tooltip(|w, c| Tooltip::new("Send  ↵    New line  ⇧↵").build(w, c))
                .on_click(cx.listener(|d, _, _, c| d.send(c))),
        );
        area.child(
            input
                .child(
                    Textarea::new(&self.draft)
                        .appearance(false)
                        .bordered(false)
                        .aria_label("Message")
                        .readonly(self.pending.is_some()),
                )
                .child(controls),
        )
    }

    fn message(&self, index: usize) -> AnyElement {
        let Some(event) = self.events.get(index) else {
            return div().into_any_element();
        };
        let user = event.kind == "prompt" && event.source == "human";
        let time = event.time.get(11..16).unwrap_or_default();
        let mut outer = column().w_full().items_center().px_4().pt_3().pb_2();
        if event.kind == "lifecycle" {
            return outer
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(MUTED))
                        .child(format!("{}  ·  {} UTC", event.text, time)),
                )
                .into_any_element();
        }
        let mut body = column()
            .w_full()
            .max_w(px(744.))
            .gap_2()
            .when(user, |s| s.items_end());
        let label = if user {
            "You".into()
        } else if event.kind == "turn" && event.source == "provider" {
            self.session()
                .map(|s| s.provider.clone())
                .unwrap_or_else(|| "Provider".into())
        } else {
            format!("{} · {}", event.source, event.kind)
        };
        let title = if event.transport.as_deref() == Some("terminal-replay-fallback") {
            format!("{label} · Terminal replay")
        } else {
            label
        };
        let text = event.text.clone();
        let copy = text.clone();
        body = body.child(
            line()
                .gap_2()
                .text_size(px(12.))
                .text_color(rgb(MUTED))
                .when(!user, |s| {
                    s.child(
                        div()
                            .text_color(rgb(MINT))
                            .child(icon("terminal", 15.).text_color(rgb(MINT))),
                    )
                })
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(SOFT))
                        .child(title),
                )
                .child(format!("{time} UTC"))
                .child(
                    div()
                        .id(("copy", index))
                        .cursor_pointer()
                        .hover(|s| s.text_color(rgb(TEXT)))
                        .child(icon("copy", 13.))
                        .tooltip(|w, c| Tooltip::new("Copy message").build(w, c))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                        }),
                ),
        );
        let content = TextView::markdown(event.id.clone(), text)
            .selectable(true)
            .scrollable(false)
            .image_source(|_| ImageSource::from(SharedString::from("icons/image.svg")))
            .on_link_click(|url, _, _, cx| {
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(url);
                }
            });
        body = body.child(
            div()
                .text_size(px(15.))
                .line_height(px(24.))
                .min_w_0()
                .when(user, |s| {
                    s.bg(rgb(0x252528))
                        .rounded(px(17.))
                        .max_w(relative(0.88))
                        .px_4()
                        .py_2p5()
                })
                .when(!user, |s| s.w_full())
                .child(content),
        );
        outer = outer.child(body);
        outer.into_any_element()
    }
    fn center(&mut self, cx: &mut Context<Self>) -> Div {
        let s = self.session();
        let title = s.map(|s| s.name.clone()).unwrap_or_else(|| {
            if self.selected.is_some() {
                "Session unavailable"
            } else {
                "New conversation"
            }
            .into()
        });
        let mut header = bar();
        if !self.sidebar {
            header = header.pl(px(90.)).child(tool(
                "side-open",
                "panel-left",
                "Show Fleet  ⌘B",
                false,
                cx,
                |d, _, _| d.sidebar = true,
            ));
        }
        header = header
            .child(
                div()
                    .max_w(relative(0.56))
                    .truncate()
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(title),
            )
            .child(drag());
        if let Some(s) = s
            && s.unread
        {
            header=header.child(tool("read","mail-open","Mark reply as read",false,cx,|d,_,_|{
                if let Some(s)=d.session(){let _=d.pipe.try_send(json!({"kind":"read","id":s.id,"turns":s.turns,"generation":s.generation}));}
            }));
        }
        header = header
            .child(tool(
                "compact",
                "message-square",
                "Conversation  ⌘1",
                !self.wide && self.sidebar,
                cx,
                |d, w, c| d.layout(false, d.files, w, c),
            ))
            .child(tool(
                "wide",
                "columns-2",
                "Wide Fleet  ⌘2",
                self.wide && self.sidebar,
                cx,
                |d, w, c| d.layout(true, d.files, w, c),
            ))
            .child(tool(
                "files",
                "panel-right",
                "Toggle workspace  ⌘3",
                self.files,
                cx,
                Self::toggle_files,
            ));
        let mut center = column()
            .h_full()
            .min_w_0()
            .flex_1()
            .overflow_hidden()
            .child(header);
        let warning = if !self.online {
            &self.diagnostic
        } else if !self.history_error.is_empty() || self.sidebar {
            &self.history_error
        } else {
            &self.notice
        };
        if !warning.is_empty() {
            center = center.child(
                div()
                    .px_4()
                    .py_2()
                    .text_size(px(12.))
                    .text_color(rgb(GOLD))
                    .child(warning.clone()),
            );
        }
        if self.selected.is_none() {
            center = center.child(
                column()
                    .id("launch")
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h_0()
                    .items_center()
                    .justify_center()
                    .px_5()
                    .child(self.launch_form(cx)),
            );
        } else if self.events.is_empty() {
            center = center.child(
                column()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .text_color(rgb(MUTED))
                    .child(icon("messages-square", 27.))
                    .child(if self.loading {
                        "Loading conversation…"
                    } else {
                        "No recorded messages"
                    }),
            );
        } else {
            let view = cx.entity();
            center = center.child(
                list(self.transcript.clone(), move |i, _, cx| {
                    view.read(cx).message(i)
                })
                .flex_1()
                .min_h_0()
                .w_full(),
            );
        }
        center.child(
            column()
                .items_center()
                .flex_shrink_0()
                .pt_2()
                .px_4()
                .child(self.composer(cx)),
        )
    }
}

impl Deck {
    fn divider(&self, edge: Edge, x: f32, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id(if edge == Edge::Fleet {
                "resize-fleet"
            } else {
                "resize-workspace"
            })
            .absolute()
            .left(px(x - 3.))
            .w(px(6.))
            .h_full()
            .cursor_col_resize()
            .hover(|s| s.bg(rgba(0x82e6bc50)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |d, e: &MouseDownEvent, _, c| {
                    c.stop_propagation();
                    if e.click_count == 2 {
                        d.split.change(edge, d.wide, d.files, None);
                        d.transcript.remeasure();
                    } else {
                        d.split.dragging = Some(edge);
                    }
                    c.notify();
                }),
            )
    }
}

impl Render for Deck {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = f32::from(w.viewport_size().width);
        let widths = self
            .split
            .widths(width, self.sidebar, self.wide, self.files);
        div()
            .size_full()
            .relative()
            .flex()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .text_size(px(14.))
            .font_family(".AppleSystemUIFont")
            .on_action(cx.listener(|d, _: &NewChat, w, c| d.new_chat(w, c)))
            .on_action(cx.listener(|d, _: &Find, w, c| d.search(w, c)))
            .on_action(cx.listener(|d, _: &Compact, w, c| d.layout(false, d.files, w, c)))
            .on_action(cx.listener(|d, _: &Wide, w, c| d.layout(true, d.files, w, c)))
            .on_action(cx.listener(|d, _: &ToggleFiles, w, c| d.toggle_files(w, c)))
            .on_action(cx.listener(|d, _: &ToggleFleet, _, c| {
                d.sidebar = !d.sidebar;
                c.notify();
            }))
            .on_action(cx.listener(|d, _: &Next, w, c| d.step(1, w, c)))
            .on_action(cx.listener(|d, _: &Previous, w, c| d.step(-1, w, c)))
            .on_action(
                cx.listener(|d, _: &FocusComposer, w, c| d.draft.update(c, |f, c| f.focus(w, c))),
            )
            .when(self.sidebar, |s| s.child(self.rail(widths.left, cx)))
            .child(self.center(cx))
            .when(self.files, |s| s.child(self.workspace(widths.right, w, cx)))
            .when(self.sidebar, |s| {
                s.child(self.divider(Edge::Fleet, widths.left, cx))
            })
            .when(self.files, |s| {
                s.child(self.divider(Edge::Workspace, width - widths.right, cx))
            })
            .when_some(self.split.dragging, |s, edge| {
                s.child(
                    div()
                        .absolute()
                        .inset_0()
                        .cursor_col_resize()
                        .on_mouse_move(cx.listener(move |d, e: &MouseMoveEvent, w, c| {
                            if !e.dragging() {
                                d.split.dragging = None;
                            } else {
                                let share =
                                    f32::from(e.position.x) / f32::from(w.viewport_size().width);
                                d.split.change(edge, d.wide, d.files, Some(share));
                                d.transcript.remeasure();
                            }
                            c.notify();
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|d, _, _, c| {
                                d.split.dragging = None;
                                c.notify();
                            }),
                        )
                        .on_mouse_up_out(
                            MouseButton::Left,
                            cx.listener(|d, _, _, c| {
                                d.split.dragging = None;
                                c.notify();
                            }),
                        ),
                )
            })
    }
}
