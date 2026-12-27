use super::*;
use gpui_component::{
    Disableable,
    button::Button,
    input::{Input, Textarea},
    menu::{DropdownMenu, PopupMenuItem},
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

mod fleet;

impl Deck {
    fn toggle_fleet(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.split.dragging = None;
        self.sidebar = !self.sidebar;
        if !self.sidebar && self.searching {
            self.clear_search(w, cx);
            self.draft.update(cx, |input, cx| input.focus(w, cx));
        }
        cx.notify();
    }

    pub(crate) fn layout(
        &mut self,
        wide: bool,
        files: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.split.dragging = None;
        self.wide = wide;
        self.sidebar = true;
        if self.files != files {
            self.toggle_files(w, cx);
        }
        self.transcript.remeasure();
        cx.notify();
    }
    pub(crate) fn new_chat(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.clear_search(w, cx);
        self.select(None, w, cx);
        self.draft.update(cx, |v, cx| v.focus(w, cx));
    }

    fn clear_search(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.searching {
            self.searching = false;
            self.query.update(cx, |q, cx| q.set_value("", w, cx));
            cx.notify();
        }
    }

    fn search(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar && self.searching {
            self.clear_search(w, cx);
            self.draft.update(cx, |d, cx| d.focus(w, cx));
        } else {
            if !self.sidebar {
                self.sidebar = true;
                self.transcript.remeasure();
            }
            self.searching = true;
            self.query.update(cx, |q, cx| q.focus(w, cx));
            cx.notify();
        }
    }

    fn filter_fleet(&mut self, filter: &'static str, w: &mut Window, cx: &mut Context<Self>) {
        self.searching = true;
        self.query.update(cx, |q, cx| {
            q.set_value(filter, w, cx);
            q.focus(w, cx);
        });
        cx.notify();
    }

    fn fleet_query(&self, cx: &App) -> String {
        if self.searching {
            self.query.read(cx).value().trim().to_owned()
        } else {
            String::new()
        }
    }

    fn open_fleet_row(&mut self, id: String, w: &mut Window, cx: &mut Context<Self>) {
        if self.searching {
            if let Some(tab) = fleet::reveal(&self.views, self.tab, &id, &mut self.folded) {
                self.tab = tab;
                self.clear_search(w, cx);
            }
            self.draft.update(cx, |d, cx| d.focus(w, cx));
        }
        self.select(Some(id), w, cx);
    }

    fn step(&mut self, delta: isize, w: &mut Window, cx: &mut Context<Self>) {
        let items = fleet::visible(
            &self.views,
            &self.sessions,
            &self.folded,
            self.tab,
            &self.fleet_query(cx),
        );
        let Some(id) = fleet::destination(&items, self.selected.as_deref(), delta) else {
            return;
        };
        if delta == 0 {
            self.open_fleet_row(id.to_owned(), w, cx);
        } else {
            self.select(Some(id.to_owned()), w, cx);
        }
    }

    fn rail(&mut self, side: f32, cx: &mut Context<Self>) -> Div {
        fleet::rail(self, side, cx)
    }
}
impl Deck {
    fn choose(&mut self, images: bool, w: &mut Window, cx: &mut Context<Self>) {
        let epoch = self.epoch;
        if !self.editing_launch(epoch) || (images && !self.provider().is_some_and(|p| p.images)) {
            return;
        }
        let provider = self.launch.provider.clone();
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
            let result = ask.await;
            let _ = view.update_in(cx, |this, w, cx| {
                // A native sheet may outlive this visit, provider or submission.
                if !this.editing_launch(epoch)
                    || (images
                        && (this.launch.provider != provider
                            || !this.provider().is_some_and(|p| p.images)))
                {
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) if images => {
                        this.status = chat::add_images(&mut this.launch.images, paths);
                    }
                    Ok(Ok(Some(paths))) => {
                        let Some(path) = paths.first() else { return };
                        if let Some(folder) = path.to_str().filter(|_| path.is_absolute()) {
                            this.launch.cwd = folder.to_owned();
                            this.sync_workspace(cx);
                            this.status.clear();
                        } else {
                            this.status = "Choose a folder with a valid UTF-8 path.".into();
                        }
                    }
                    Ok(Ok(None)) => return,
                    _ => this.status = "Couldn’t open the picker. Try again.".into(),
                }
                this.draft.update(cx, |d, c| d.focus(w, c));
                cx.notify();
            });
        })
        .detach();
    }

    fn editing_launch(&self, epoch: u64) -> bool {
        self.epoch == epoch
            && self.selected.is_none()
            && !self.pending.as_ref().is_some_and(|p| p.key.is_empty())
    }

    fn launch_form(&self, cx: &mut Context<Self>) -> Div {
        let form = &self.launch;
        let epoch = self.epoch;
        let editable = self.editing_launch(epoch);
        let caption = |label: &'static str| {
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(MUTED))
                .child(label)
        };
        let mut providers = line().gap_1p5().flex_wrap();
        for (i, p) in self.providers.iter().enumerate() {
            let active = p.id == form.provider;
            let provider = p.id.clone();
            let hint = if !active && !form.images.is_empty() {
                "Changing provider clears the model, effort and attached images"
            } else {
                "Choose a provider for the first message"
            };
            providers = providers.child(
                chat::option(("provider", i), p.label.clone(), active, editable)
                    .tooltip(move |w, c| Tooltip::new(hint).build(w, c))
                    .on_click(cx.listener(move |d, _, w, c| {
                        if d.editing_launch(epoch) && d.launch.provider != provider {
                            if !d.launch.provider.is_empty() {
                                d.launch.effort.clear();
                                d.model.update(c, |m, c| m.set_value("", w, c));
                            }
                            d.launch.provider = provider.clone();
                            d.launch.write = false;
                            if !d.launch.images.is_empty() {
                                d.launch.images.clear();
                                d.status = "Images removed after changing provider.".into();
                            }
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
        let project = basename(std::path::Path::new(&form.cwd));
        let effort_label = |value: &str| {
            if value.is_empty() {
                "Default".to_owned()
            } else {
                value.to_owned()
            }
        };
        let view = cx.entity().downgrade();
        let selected = form.effort.clone();
        let provider = form.provider.clone();
        let choices = self.efforts.clone();
        let effort = Button::new("effort")
            .label(effort_label(&selected))
            .dropdown_caret(true)
            .disabled(!editable || choices.is_empty())
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                for value in std::iter::once(String::new()).chain(choices.iter().cloned()) {
                    let view = view.clone();
                    let provider = provider.clone();
                    menu = menu.item(
                        PopupMenuItem::new(effort_label(&value))
                            .checked(selected == value)
                            .on_click(move |_, _, app| {
                                let _ = view.update(app, |d, c| {
                                    if d.editing_launch(epoch)
                                        && d.launch.provider == provider
                                        && (value.is_empty() || d.efforts.contains(&value))
                                    {
                                        d.launch.effort = value.clone();
                                        c.notify();
                                    }
                                });
                            }),
                    );
                }
                menu
            });
        let mut access = line().flex_wrap().gap_1p5();
        for (i, label) in ["Read only", "Workspace write"].into_iter().enumerate() {
            let write = i == 1;
            access = access.child(
                chat::option(("access", i), label, form.write == write, editable).on_click(
                    cx.listener(move |d, _, _, c| {
                        if d.editing_launch(epoch) {
                            d.launch.write = write;
                            c.notify();
                        }
                    }),
                ),
            );
        }
        column()
            .w_full()
            .max_w(px(536.))
            .flex_shrink_0()
            .py_4()
            .gap_3()
            .text_size(px(13.))
            .child(
                column()
                    .gap_1()
                    .mb_1()
                    .child(
                        div()
                            .text_size(px(23.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("New conversation"),
                    )
                    .child(
                        div()
                            .text_color(rgb(MUTED))
                            .child("Your first message starts a detached session."),
                    ),
            )
            .child(
                column().gap_1p5().child(caption("Project folder")).child(
                    line()
                        .id("choose")
                        .gap_2()
                        .px_2p5()
                        .h(px(36.))
                        .border_1()
                        .border_color(rgb(LINE))
                        .rounded_lg()
                        .text_color(rgb(SOFT))
                        .when(editable, |s| s.cursor_pointer().hover(|s| s.bg(rgb(HOVER))))
                        .child(icon("folder-open", 16.))
                        .when(!project.is_empty(), |s| {
                            s.child(
                                div()
                                    .max_w(relative(0.45))
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(TEXT))
                                    .child(project),
                            )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .when(!form.cwd.is_empty(), |s| s.text_color(rgb(MUTED)))
                                .child(folder.clone()),
                        )
                        .child(icon("chevron-down", 14.))
                        .tooltip(move |w, c| Tooltip::new(folder.clone()).build(w, c))
                        .on_click(cx.listener(move |d, _, w, c| {
                            if d.editing_launch(epoch) {
                                d.choose(false, w, c)
                            }
                        })),
                ),
            )
            .child(
                column()
                    .gap_1p5()
                    .child(caption("Provider"))
                    .child(providers),
            )
            .child(
                line()
                    .gap_2()
                    .child(
                        column()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .child(caption("Model"))
                            .child(
                                Input::new(&self.model)
                                    .readonly(!editable)
                                    .aria_label("Model identifier"),
                            ),
                    )
                    .child(column().gap_1p5().child(caption("Effort")).child(effort)),
            )
            .child(
                column()
                    .gap_1p5()
                    .child(caption("Sandbox"))
                    .child(access)
                    .when_some(
                        self.provider().and_then(|p| {
                            if form.write {
                                Some(&p.approval)
                            } else {
                                p.read_approval.as_ref()
                            }
                        }),
                        |s, approval| {
                            s.child(
                                div()
                                    .text_color(rgb(MUTED))
                                    .text_size(px(12.))
                                    .child(format!("Provider approval · {approval}")),
                            )
                        },
                    ),
            )
    }

    fn attachments(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let epoch = self.epoch;
        let editable = self.editing_launch(epoch);
        let mut photos = line().id("photos").overflow_x_scroll().gap_2().py_1();
        for (i, path) in self.launch.images.iter().cloned().enumerate() {
            let hint = path.display().to_string();
            let name = basename(&path);
            photos = photos.child(
                line()
                    .id(("photo", i))
                    .rounded_lg()
                    .gap_1p5()
                    .p_1()
                    .bg(rgb(BG))
                    .flex_shrink_0()
                    .child(
                        img(path.clone())
                            .size(px(38.))
                            .rounded_md()
                            .object_fit(ObjectFit::Cover),
                    )
                    .child(
                        div()
                            .max_w(px(112.))
                            .truncate()
                            .text_size(px(12.))
                            .text_color(rgb(SOFT))
                            .child(name),
                    )
                    .tooltip(move |w, c| Tooltip::new(hint.clone()).build(w, c))
                    .when(editable, |s| {
                        s.child(
                            line()
                                .id("remove")
                                .justify_center()
                                .size(px(24.))
                                .rounded_full()
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(SELECT)))
                                .child(icon("x", 13.))
                                .tooltip(|w, c| Tooltip::new("Remove image").build(w, c))
                                .on_click(cx.listener(move |d, _, w, c| {
                                    if d.editing_launch(epoch) {
                                        d.launch.images.retain(|p| p != &path);
                                        d.draft.update(c, |f, c| f.focus(w, c));
                                        c.notify();
                                    }
                                })),
                        )
                    }),
            );
        }
        photos
    }

    fn composer(&self, cx: &mut Context<Self>) -> Div {
        let epoch = self.epoch;
        let key = self.key();
        let pending_here = self.pending.as_ref().map(|p| p.key == key);
        let uncertain = self.uncertain.contains(&key);
        let draft = self.draft.read(cx).value();
        let state = chat::Composer::new(
            self.hold(),
            self.selected.is_some() && self.session().is_none_or(|s| s.hold().is_some()),
            pending_here,
            uncertain,
            self.online(),
            &draft,
        );
        let mut area = column().w_full().max_w(px(chat::MEASURE)).gap_2().mb_4();
        if self.status == "Submitted to broker" {
            if state.hold.is_none() && draft.is_empty() {
                area = area.child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(MUTED))
                        .child(self.status.clone()),
                );
            }
        } else if !self.status.is_empty() {
            area = area.child(
                chat::notice("status", &self.status).child(
                    line()
                        .id("dismiss")
                        .size(px(25.))
                        .justify_center()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(SELECT)))
                        .child(icon("x", 13.))
                        .tooltip(|w, c| Tooltip::new("Dismiss details").build(w, c))
                        .on_click(cx.listener(move |d, _, _, c| {
                            if d.epoch == epoch {
                                d.status.clear();
                                c.notify();
                            }
                        })),
                ),
            );
        }
        if let Some(reason) = state.hold {
            let reason = if state.can_review && self.selected.is_none() {
                "Delivery uncertain. Check Fleet for the new conversation before retrying."
            } else {
                reason
            };
            let waiting = pending_here.is_some();
            let glyph = if waiting {
                "clock"
            } else if uncertain {
                "circle-alert"
            } else if self.selected.is_none() && self.online() {
                "chevron-up"
            } else {
                "lock-keyhole"
            };
            let mut hold = line()
                .gap_2()
                .text_size(px(12.5))
                .line_height(px(18.))
                .text_color(rgb(if waiting || state.read_only {
                    SOFT
                } else {
                    GOLD
                }))
                .child(icon(glyph, 14.))
                .child(div().flex_1().min_w_0().child(reason));
            if state.can_review {
                hold = hold.child(
                    chip("reviewed", "I checked delivery")
                        .tooltip(|w, c| {
                            Tooltip::new("Allow another attempt without sending").build(w, c)
                        })
                        .on_click(cx.listener(move |d, _, w, c| {
                            if d.epoch == epoch
                                && d.online()
                                && d.pending.is_none()
                                && d.uncertain.remove(&key)
                            {
                                d.status.clear();
                                d.draft.update(c, |f, c| f.focus(w, c));
                                c.notify();
                            }
                        })),
                );
            }
            area = area.child(hold);
        }
        let mut input = column()
            .border_1()
            .border_color(rgb(if uncertain {
                GOLD
            } else if state.read_only {
                LINE
            } else {
                0x414146
            }))
            .bg(rgb(if state.read_only { 0x1c1c1f } else { 0x242427 }))
            .rounded(px(18.))
            .px_3()
            .py_2()
            .gap_1()
            .text_size(px(15.))
            .line_height(px(22.));
        let mut controls = line().gap_2().text_size(px(12.)).text_color(rgb(SOFT));
        if self.selected.is_none() {
            let count = self.launch.images.len();
            if count > 0 {
                input = input.child(self.attachments(cx));
                controls = controls.child(format!("{count}/{}", chat::IMAGE_LIMIT));
            }
            if self.provider().is_some_and(|p| p.images)
                && count < chat::IMAGE_LIMIT
                && !state.read_only
            {
                controls = controls.child(tool(
                    "attach",
                    "plus",
                    "Add images to the first message · PNG, JPEG or WebP",
                    false,
                    cx,
                    |d, w, c| d.choose(true, w, c),
                ));
            }
        }
        let meta = self
            .session()
            .map(|s| s.identity.clone())
            .unwrap_or_else(|| {
                if self.selected.is_none() {
                    self.provider()
                        .map(|p| p.label.clone())
                        .unwrap_or_else(|| "⇧↵ for a new line".into())
                } else {
                    "Session unavailable".into()
                }
            });
        let enabled = state.can_send;
        let hint = state.hold.unwrap_or(if enabled {
            "Send  ↵     New line  ⇧↵"
        } else {
            "Write a message to send"
        });
        controls = controls
            .child(
                div()
                    .id("composer-meta")
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_color(rgb(MUTED))
                    .child(meta.clone())
                    .tooltip(move |w, c| {
                        Tooltip::new(format!("{meta}   ·   Focus message  ⌘L")).build(w, c)
                    })
                    .on_click(cx.listener(|d, _, w, c| d.draft.update(c, |f, c| f.focus(w, c)))),
            )
            .when(!self.events.is_empty(), |s| {
                s.child(tool(
                    "latest",
                    "arrow-down",
                    "Jump to latest and follow new messages",
                    false,
                    cx,
                    |d, _, _| {
                        d.transcript.set_follow_mode(FollowMode::Tail);
                    },
                ))
            })
            .child(
                line()
                    .id("send")
                    .justify_center()
                    .rounded_full()
                    .size(px(32.))
                    .flex_shrink_0()
                    .bg(rgb(if enabled { TEXT } else { 0x3c3c40 }))
                    .child(
                        icon(
                            if pending_here == Some(true) {
                                "clock"
                            } else {
                                "arrow-up"
                            },
                            18.,
                        )
                        .text_color(rgb(if enabled { BG } else { MUTED })),
                    )
                    .tooltip(move |w, c| Tooltip::new(hint).build(w, c))
                    .when(enabled, |s| {
                        s.cursor_pointer()
                            .hover(|s| s.bg(rgb(MINT)))
                            .on_click(cx.listener(move |d, _, w, c| {
                                if d.epoch == epoch {
                                    d.send(c);
                                    d.draft.update(c, |f, c| f.focus(w, c));
                                }
                            }))
                    }),
            );
        area.child(
            input
                // Textarea emits PressEnter and propagates the action on
                // submit. Consume it before macOS can also insert a newline
                // into a held or pending draft. Shift-Return stays in the field.
                .on_action(|_: &gpui_component::input::Enter, _, c| c.stop_propagation())
                .child(
                    Textarea::new(&self.draft)
                        .appearance(false)
                        .bordered(false)
                        .aria_label("Message")
                        .readonly(state.read_only),
                )
                .child(controls),
        )
    }

    fn message(&self, index: usize) -> AnyElement {
        let Some(event) = self.events.get(index) else {
            return div().into_any_element();
        };
        let provider = self
            .session()
            .map(|s| {
                self.providers
                    .iter()
                    .find(|p| p.id == s.provider)
                    .map(|p| p.label.as_str())
                    .unwrap_or(&s.provider)
            })
            .unwrap_or("Provider");
        let previous = index.checked_sub(1).and_then(|i| self.events.get(i));
        chat::message(event, previous, provider, self.epoch)
    }

    fn center(&mut self, cx: &mut Context<Self>) -> Div {
        let session = self.session();
        let title = session.map(|s| s.name.clone()).unwrap_or_else(|| {
            if self.selected.is_some() {
                "Session unavailable"
            } else if !self.initialized {
                "Cyberdeck"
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
                Self::toggle_fleet,
            ));
        }
        let mut heading = column()
            .id("chat-title")
            .min_w_0()
            .max_w(relative(0.56))
            .tooltip({
                let title = title.clone();
                move |w, c| Tooltip::new(title.clone()).build(w, c)
            })
            .child(
                div()
                    .truncate()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            );
        if let Some(s) = session {
            let status: &str = if !self.online() {
                self.connection.label()
            } else if self.loading {
                "Loading history…"
            } else {
                &s.status
            };
            heading = heading.child(
                div()
                    .truncate()
                    .text_size(px(11.5))
                    .text_color(rgb(mood(status)))
                    .child(status.to_owned()),
            );
        }
        header = header.child(heading).child(drag());
        if let Some(s) = session
            && s.unread
            && self.online()
        {
            let epoch = self.epoch;
            let (turns, generation) = (s.turns, s.generation);
            header = header.child(tool(
                "read",
                "mail-open",
                "Mark reply as read",
                false,
                cx,
                move |d, _, _| {
                    if d.online()
                        && d.epoch == epoch
                        && let Some(s) = d.session()
                        && s.unread
                        && (s.turns, s.generation) == (turns, generation)
                    {
                        let read = json!({
                            "kind": "read",
                            "id": s.id,
                            "turns": turns,
                            "generation": generation,
                        });
                        if d.pipe.try_send(read).is_err() {
                            d.status = "Couldn’t mark the reply as read. Try again.".into();
                        }
                    }
                },
            ));
        }
        header = header
            .child(tool(
                "compact",
                "message-square",
                "Compact Fleet  ⌘1",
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
        let (warning, action) = match &self.connection {
            Connection::Connecting => ("", None),
            Connection::Closed(message) => (message.as_str(), Some("Reconnect  ⌘R")),
            Connection::Offline(message) => (message.as_str(), None),
            Connection::Online if !self.history_error.is_empty() => {
                (self.history_error.as_str(), Some("Reload  ⌘R"))
            }
            Connection::Online if !self.sidebar => (self.notice.as_str(), None),
            Connection::Online => ("", None),
        };
        if !warning.is_empty() {
            let notice = chat::notice("connection", warning)
                .max_w(px(chat::MEASURE))
                .when_some(action, |s, action| {
                    s.child(
                        chip("reload-adapter", action)
                            .flex_shrink_0()
                            .on_click(cx.listener(|d, _, w, c| d.reload(w, c))),
                    )
                });
            center = center.child(
                column()
                    .items_center()
                    .flex_shrink_0()
                    .px_4()
                    .pt_2()
                    .child(notice),
            );
        }
        if !self.initialized {
            return center.child(
                column()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .text_color(rgb(MUTED))
                    .child(icon("messages-square", 27.))
                    .child(match &self.connection {
                        Connection::Closed(_) => "Reconnect to load conversations",
                        Connection::Offline(_) => "Waiting for the broker…",
                        _ if self.restoring() => "Restoring last conversation…",
                        _ => "Connecting to Cyberdeck…",
                    })
                    .child(
                        div()
                            .id("new-while-offline")
                            .cursor_pointer()
                            .text_color(rgb(MINT))
                            .hover(|s| s.underline())
                            .child("New conversation   ⌘N")
                            .on_click(cx.listener(|d, _, w, c| d.new_chat(w, c))),
                    ),
            );
        }
        if self.selected.is_none() {
            // Shrink the spacers before the form so the top remains reachable in
            // a short window, including with attachments and an eight-line draft.
            center = center.child(
                column()
                    .id("launch")
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h_0()
                    .items_center()
                    .px_4()
                    .child(div().flex_1())
                    .child(self.launch_form(cx))
                    .child(div().flex_1()),
            );
        } else if self.events.is_empty() {
            center = center.child(
                column()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(rgb(MUTED))
                    .child(icon("messages-square", 24.))
                    .child(if !self.online() || !self.history_error.is_empty() {
                        "History unavailable"
                    } else if self.loading {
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

mod chat;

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
            .track_focus(&self.focus)
            .on_action(|_: &CloseWindow, w, _| w.remove_window())
            .on_action(|_: &Minimize, w, _| w.minimize_window())
            .on_action(|_: &Zoom, w, _| w.zoom_window())
            .on_action(|_: &FullScreen, w, _| w.toggle_fullscreen())
            .on_action(cx.listener(|d, _: &Reload, w, c| d.reload(w, c)))
            .on_action(cx.listener(|d, _: &ResetSizes, _, c| {
                d.split = split::Split::default();
                d.transcript.remeasure();
                c.notify();
            }))
            .on_action(cx.listener(|d, _: &NewChat, w, c| d.new_chat(w, c)))
            .on_action(cx.listener(|d, _: &Find, w, c| d.search(w, c)))
            .on_action(cx.listener(|d, _: &FindFile, w, c| d.find_file(w, c)))
            .on_action(cx.listener(|d, _: &Compact, w, c| d.layout(false, d.files, w, c)))
            .on_action(cx.listener(|d, _: &Wide, w, c| d.layout(true, d.files, w, c)))
            .on_action(cx.listener(|d, _: &ToggleFiles, w, c| d.toggle_files(w, c)))
            .on_action(cx.listener(|d, _: &ToggleChanges, w, c| d.toggle_changes(w, c)))
            .on_action(cx.listener(|d, _: &ToggleFleet, w, c| d.toggle_fleet(w, c)))
            .on_action(cx.listener(|d, _: &Next, w, c| d.step(1, w, c)))
            .on_action(cx.listener(|d, _: &Previous, w, c| d.step(-1, w, c)))
            .on_action(cx.listener(|d, _: &FocusComposer, w, c| {
                if d.initialized {
                    d.draft.update(c, |f, c| f.focus(w, c));
                } else {
                    d.new_chat(w, c);
                }
            }))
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
                                // List invalidates its height cache on width changes.
                                // Avoid a full transcript walk on every mouse move.
                                d.split.change(edge, d.wide, d.files, Some(share));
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
