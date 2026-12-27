use super::*;
use crate::ui::*;
use gpui_component::input::{Editor, EditorState, Input};
use std::collections::BTreeSet;

#[derive(Default)]
pub struct Workspace {
    pub(crate) root: PathBuf,
    pub(crate) expanded: BTreeSet<PathBuf>,
    entries: Vec<files::Entry>,
    tabs: Vec<PathBuf>,
    active: Option<PathBuf>,
    pub(crate) editor: Option<Entity<EditorState>>,
    pub(crate) error: String,
    tree_error: String,
    hide_tree: bool,
    filter: Option<Entity<InputState>>,
    revision: u64,
}

impl Deck {
    pub fn sync_workspace(&mut self, cx: &mut Context<Self>) {
        let root = PathBuf::from(self.folder());
        if self.inspector.root != root {
            self.inspector = Workspace {
                root,
                ..Default::default()
            };
            if self.files {
                self.refresh_files(cx);
            }
        }
    }
    pub fn toggle_files(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.files = !self.files;
        if self.files {
            if self.inspector.filter.is_none() {
                self.init_filter(w, cx);
            }
            self.refresh_files(cx);
        }
        self.transcript.remeasure();
        cx.notify();
    }
    fn init_filter(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let filter = cx.new(|cx| InputState::new(w, cx).placeholder("Filter files…"));
        cx.subscribe(&filter, |_, _, _: &InputEvent, cx| cx.notify())
            .detach();
        self.inspector.filter = Some(filter);
    }
    pub(crate) fn refresh_files(&mut self, cx: &mut Context<Self>) {
        let p = &mut self.inspector;
        if p.root.as_os_str().is_empty() {
            return;
        }
        p.revision += 1;
        let revision = p.revision;
        let root = p.root.clone();
        let expanded = p.expanded.clone();
        let request = root.clone();
        let task = cx
            .background_executor()
            .spawn(async move { files::tree(&request, &expanded) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let p = &mut this.inspector;
                if p.root != root || p.revision != revision {
                    return;
                }
                p.tree_error.clear();
                match result {
                    Ok(rows) => {
                        if rows.len() >= 600 {
                            p.tree_error = "Showing first 600 entries".into();
                        }
                        p.entries = rows;
                    }
                    Err(e) => p.tree_error = e.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }
    pub(crate) fn open_file(&mut self, path: PathBuf, w: &mut Window, cx: &mut Context<Self>) {
        let p = &mut self.inspector;
        if !p.tabs.contains(&path) {
            p.tabs.push(path.clone());
        }
        p.active = Some(path.clone());
        p.editor = None;
        p.error = "Loading…".into();
        let root = p.root.clone();
        let request = path.clone();
        let task = cx
            .background_executor()
            .spawn(async move { files::load(&root, &request) });
        cx.spawn_in(w, async move |this, cx| {
            let value = task.await;
            let _ = this.update_in(cx, |this, w, cx| {
                let p = &mut this.inspector;
                if p.active.as_ref() != Some(&path) {
                    return;
                }
                match value {
                    Ok(text) => {
                        p.error.clear();
                        p.editor = Some(cx.new(|cx| {
                            EditorState::new(w, cx)
                                .language(files::language(&path))
                                .line_number(true)
                                .soft_wrap(true)
                                .default_value(text)
                        }));
                    }
                    Err(e) => p.error = e.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    pub fn workspace(&mut self, width: f32, w: &mut Window, cx: &mut Context<Self>) -> Div {
        if self.inspector.filter.is_none() {
            self.init_filter(w, cx);
        }
        let p = &self.inspector;

        let filter = p.filter.as_ref().unwrap();
        let search = filter.read(cx).value().to_lowercase();
        let mut tree = column()
            .id("files")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2();
        for (ix, row) in p.entries.iter().enumerate() {
            if !row.name.to_lowercase().contains(&search) {
                continue;
            }
            let path = row.path.clone();
            let dir = row.dir;
            let active = p.active.as_ref() == Some(&path);
            let opened = p.expanded.contains(&path);
            tree = tree.child(
                line()
                    .id(("entry", ix))
                    .h(px(30.))
                    .flex_shrink_0()
                    .gap_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .pl(px(6. + (row.depth.min(5) as f32) * 12.))
                    .pr_1()
                    .hover(|s| s.bg(rgb(HOVER)))
                    .when(active, |s| s.bg(rgb(SELECT)))
                    .text_color(rgb(if active { TEXT } else { SOFT }))
                    .child(icon(
                        if dir {
                            if opened {
                                "chevron-down"
                            } else {
                                "chevron-right"
                            }
                        } else {
                            "file-code"
                        },
                        14.,
                    ))
                    .child(div().truncate().child(row.name.clone()))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if dir {
                            let set = &mut this.inspector.expanded;
                            if !set.remove(&path) {
                                set.insert(path.clone());
                            }
                            this.refresh_files(cx);
                        } else {
                            this.open_file(path.clone(), w, cx);
                        }
                    })),
            );
        }
        let mut tabs = line()
            .id("tabs")
            .gap_1()
            .overflow_x_scroll()
            .flex_1()
            .min_w_0();
        for (ix, path) in p.tabs.iter().cloned().enumerate() {
            let name = basename(&path);
            let active = p.active.as_ref() == Some(&path);
            let to_open = path.clone();
            tabs =
                tabs.child(
                    line()
                        .id(("file-tab", ix))
                        .gap_2()
                        .px_2()
                        .h(px(29.))
                        .rounded_md()
                        .flex_shrink_0()
                        .when(active, |s| s.bg(rgb(SELECT)))
                        .hover(|s| s.bg(rgb(HOVER)))
                        .cursor_pointer()
                        .child(icon("file-code", 14.))
                        .child(name)
                        .child(div().id(("close-tab", ix)).child(icon("x", 13.)).on_click(
                            cx.listener(move |this, _, w, cx| {
                                cx.stop_propagation();
                                let p = &mut this.inspector;
                                p.tabs.retain(|v| v != &path);
                                if p.active.as_ref() == Some(&path) {
                                    p.editor = None;
                                    p.active = None;
                                    p.error.clear();
                                    if let Some(next) = p.tabs.last().cloned() {
                                        this.open_file(next, w, cx);
                                    }
                                }
                                cx.notify();
                            }),
                        ))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.open_file(to_open.clone(), w, cx)
                        })),
                );
        }
        let mut pane = column().flex_1().min_w_0().overflow_hidden();
        if let Some(editor) = &p.editor {
            pane = pane.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .py_2()
                    .font_family("Menlo")
                    .text_size(px(13.))
                    .line_height(px(21.))
                    .child(
                        Editor::new(editor)
                            .readonly(true)
                            .appearance(false)
                            .h(relative(1.))
                            .aria_label("Source preview"),
                    ),
            );
        } else {
            pane = pane
                .items_center()
                .justify_center()
                .text_color(rgb(MUTED))
                .gap_3()
                .child(icon("files", 28.))
                .child(if !p.error.is_empty() {
                    p.error.clone()
                } else if p.root.as_os_str().is_empty() {
                    "Choose a project folder".into()
                } else {
                    "Select a file to preview".into()
                });
        }
        let path = p
            .active
            .as_ref()
            .and_then(|f| f.strip_prefix(&p.root).ok())
            .map(|r| r.display().to_string())
            .unwrap_or_default();
        let area = column()
            .w(px((width * 0.35).clamp(137., 245.)))
            .h_full()
            .border_l_1()
            .border_color(rgb(LINE))
            .bg(rgb(0x171719))
            .child(
                div()
                    .mx_2()
                    .mt_2()
                    .child(Input::new(filter).aria_label("Filter visible files")),
            )
            .child(tree)
            .when(!p.tree_error.is_empty(), |s| {
                s.child(div().p_2().child(p.tree_error.clone()))
            });
        column()
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(BG))
            .overflow_hidden()
            .text_size(px(13.))
            .border_l_1()
            .border_color(rgb(LINE))
            .child(
                bar()
                    .child(tabs)
                    .child(tool(
                        "tree",
                        "folder-tree",
                        "Toggle file tree",
                        !p.hide_tree,
                        cx,
                        |d, _, c| {
                            d.inspector.hide_tree = !d.inspector.hide_tree;
                            c.notify();
                        },
                    ))
                    .child(tool(
                        "reload",
                        "refresh-cw",
                        "Reload files",
                        false,
                        cx,
                        |d, w, c| {
                            d.refresh_files(c);
                            if let Some(a) = d.inspector.active.clone() {
                                d.open_file(a, w, c);
                            }
                        },
                    ))
                    .child(tool(
                        "close-files",
                        "panel-right-close",
                        "Close workspace  ⌘3",
                        true,
                        cx,
                        |d, w, c| d.toggle_files(w, c),
                    )),
            )
            .child(
                line()
                    .h(px(41.))
                    .border_b_1()
                    .border_color(rgb(LINE))
                    .px_3()
                    .gap_2()
                    .text_color(rgb(MUTED))
                    .child(icon("folder", 15.))
                    .child(div().truncate().flex_1().child(format!(
                        "{}  /  {}",
                        basename(&p.root),
                        path
                    )))
                    .child(icon("lock-keyhole", 13.))
                    .child("Read only"),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(pane)
                    .when(!p.hide_tree, |s| s.child(area)),
            )
    }
}
pub fn basename(path: &std::path::Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}
