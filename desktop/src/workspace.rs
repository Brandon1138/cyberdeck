use super::*;
use crate::ui::*;
use gpui_component::{
    input::{Editor, EditorState, Input},
    tooltip::Tooltip,
};
use std::{collections::BTreeSet, ops::Range, path::Path, sync::Arc};

const SPLIT_AT: f32 = 520.;
// Four toolbar buttons, gaps, padding and the workspace border.
const TOOLBAR_SPACE: f32 = 166.;

// A new allocation identifies each visit, including a reload of the same path
// or a return to the same root after Workspace was replaced. Tree and preview
// reads are independent. An obsolete completion must not consume the new one.
#[derive(Default)]
struct Request(Option<Arc<PathBuf>>);

impl Request {
    fn start(&mut self, path: &Path) -> Arc<PathBuf> {
        let ticket = Arc::new(path.to_owned());
        self.0 = Some(ticket.clone());
        ticket
    }

    fn finish(&mut self, ticket: &Arc<PathBuf>) -> bool {
        if self
            .0
            .as_ref()
            .is_some_and(|latest| Arc::ptr_eq(latest, ticket))
        {
            self.0 = None;
            true
        } else {
            false
        }
    }

    fn pending(&self) -> bool {
        self.0.is_some()
    }
}

#[derive(PartialEq, Debug, Clone, Copy)]
enum Panes {
    Files,
    Preview,
    Split,
}

#[derive(Default)]
pub struct Workspace {
    pub(crate) root: PathBuf,
    changes: Option<Entity<changes::Changes>>,
    pub(crate) expanded: BTreeSet<PathBuf>,
    tree: files::Tree,
    tree_read: Request,
    tree_error: String,
    filter: Option<Entity<InputState>>,
    filter_cursor: usize,
    filter_scroll: ScrollHandle,
    hide_tree: bool,
    browsing: bool,
    tabs: Vec<PathBuf>,
    active: Option<PathBuf>,
    preview_read: Request,
    pub(crate) editor: Option<Entity<EditorState>>,
    pub(crate) error: String,
    details: String,
}

impl Workspace {
    #[cfg(feature = "visual-test")]
    pub(crate) fn showing_change(&self, path: &str, contained: &str, cx: &App) -> bool {
        self.changes
            .as_ref()
            .is_some_and(|v| v.read(cx).showing(path, contained))
    }

    #[cfg(feature = "visual-test")]
    pub(crate) fn filter_visible(&self, query: &'static str, w: &mut Window, cx: &mut App) -> bool {
        let Some(filter) = &self.filter else {
            return false;
        };
        if self.tree_read.pending() || !filter.focus_handle(cx).is_focused(w) {
            return false;
        }
        assert!(
            self.matching(query).next().is_some(),
            "filter has no matches"
        );
        filter.update(cx, |f, c| f.set_value(query, w, c));
        true
    }

    pub(crate) fn active_path(&self) -> Option<&Path> {
        self.active.as_deref()
    }

    fn clear_preview(&mut self) {
        self.preview_read = Request::default();
        self.editor = None;
        self.error.clear();
        self.details.clear();
    }

    fn suspend(&mut self) {
        self.changes = None;
        self.tree_read = Request::default();
        self.tree = files::Tree::default();
        self.tree_error.clear();
        self.clear_preview();
    }

    // Return true only if a fresh read is needed. Reselecting a loaded tab
    // should restore its view from the narrow browser without losing scroll.
    fn select_tab(&mut self, path: PathBuf) -> bool {
        if files::relative_path(&self.root, &path).is_none() {
            return false;
        }
        self.browsing = false;
        if self.active.as_ref() == Some(&path) {
            return !self.error.is_empty();
        }
        self.clear_preview();
        if !self.tabs.contains(&path) {
            self.tabs.push(path.clone());
        }
        self.active = Some(path);
        true
    }

    fn close_tab(&mut self, path: &Path) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab == path) else {
            return false;
        };
        self.tabs.remove(index);
        if self.active_path() != Some(path) {
            return false;
        }
        self.clear_preview();
        self.active = self.tabs.get(index).or_else(|| self.tabs.last()).cloned();
        self.browsing = false;
        self.active.is_some()
    }

    fn panes(&self, width: f32) -> Panes {
        if self.root.as_os_str().is_empty() {
            Panes::Preview
        } else if self.active.is_none() || (width < SPLIT_AT && self.browsing) {
            Panes::Files
        } else if width < SPLIT_AT || self.hide_tree {
            Panes::Preview
        } else {
            Panes::Split
        }
    }

    fn toggle_tree(&mut self, width: f32) {
        if width < SPLIT_AT {
            self.browsing = !self.browsing;
        } else {
            self.hide_tree = !self.hide_tree;
        }
    }

    fn filter_text(&self, cx: &App) -> String {
        self.filter
            .as_ref()
            .map(|f| f.read(cx).value().trim().to_lowercase())
            .unwrap_or_default()
    }

    fn matching(&self, query: &str) -> impl Iterator<Item = (usize, &files::Entry)> {
        self.tree
            .entries
            .iter()
            .enumerate()
            .filter(move |(_, row)| {
                if query.is_empty() {
                    return true;
                }
                let relative = row.path.strip_prefix(&self.root).unwrap_or(&row.path);
                let name = relative.to_string_lossy().to_lowercase();
                query.split_whitespace().all(|word| name.contains(word))
            })
    }

    fn tab_parent(&self, path: &Path) -> Option<String> {
        if !self
            .tabs
            .iter()
            .any(|other| other != path && other.file_name() == path.file_name())
        {
            return None;
        }
        let parent = files::relative_path(&self.root, path)?.parent()?;
        Some(if parent.as_os_str().is_empty() {
            basename(&self.root)
        } else {
            parent.display().to_string()
        })
    }
}

// Reserve space for both arrows on overflow. Paging the strip around the
// selected tab keeps a newly opened file and its close button in reach.
fn visible_tabs(count: usize, active: usize, available: f32) -> Range<usize> {
    let fit = (available / 130.) as usize;
    if count <= fit {
        return 0..count;
    }
    let page = (((available - 56.) / 130.) as usize).max(1);
    let start = active / page * page;
    start..(start + page).min(count)
}

fn preview_details(text: &str) -> String {
    let lines = text.lines().count();
    let unit = if lines == 1 { "line" } else { "lines" };
    let bytes = if text.len() < 1024 {
        format!("{} B", text.len())
    } else {
        format!("{:.1} KiB", text.len() as f32 / 1024.)
    };
    format!("{lines} {unit}  ·  {bytes}")
}

impl Deck {
    pub fn sync_workspace(&mut self, cx: &mut Context<Self>) {
        let root = PathBuf::from(self.folder());
        if self.inspector.root != root {
            let changes = self.inspector.changes.take();
            self.inspector = Workspace {
                root,
                changes,
                ..Default::default()
            };
            if self.files {
                if self.inspector.changes.is_some() {
                    self.refresh_changes(cx);
                } else {
                    self.refresh_files(cx);
                }
            }
        }
    }

    fn refresh_changes(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = &self.inspector.changes {
            view.update(cx, |view, cx| view.show(&self.inspector.root, cx));
        }
    }

    pub(crate) fn toggle_changes(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.split.dragging = None;
        if self.inspector.changes.take().is_some() {
            self.refresh_files(cx);
            self.draft.update(cx, |d, cx| d.focus(w, cx));
        } else {
            self.files = true;
            let view = cx.new(changes::Changes::new);
            cx.subscribe_in(&view, w, |d, source, changes::OpenSource(path), w, c| {
                if !d.files
                    || d.inspector.changes.as_ref() != Some(&source)
                    || files::relative_path(&d.inspector.root, path).is_none()
                {
                    return;
                }
                d.inspector.changes = None;
                d.refresh_files(c);
                d.focus.focus(w, c);
                d.inspector.select_tab(path.clone());
                d.load_preview(w, c);
                c.notify();
            })
            .detach();
            view.update(cx, |view, cx| view.focus_list(w, cx));
            self.inspector.changes = Some(view);
            self.refresh_changes(cx);
        }
        cx.notify();
    }

    pub fn toggle_files(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.split.dragging = None;
        self.files = !self.files;
        if self.files {
            self.reload_workspace(w, cx);
        } else {
            self.inspector.suspend();
            self.draft.update(cx, |input, cx| input.focus(w, cx));
        }
        self.transcript.remeasure();
        cx.notify();
    }

    pub(crate) fn find_file(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.split.dragging = None;
        if !self.files {
            self.toggle_files(w, cx);
        } else if self.inspector.changes.take().is_some() {
            self.refresh_files(cx);
        }
        if self.inspector.root.as_os_str().is_empty() {
            self.focus.focus(w, cx);
            cx.notify();
            return;
        }
        self.inspector.browsing = true;
        self.inspector.hide_tree = false;
        if self.inspector.filter.is_none() {
            self.init_filter(w, cx);
        }
        if let Some(input) = &self.inspector.filter {
            input.update(cx, |f, c| {
                f.focus(w, c);
                f.select_all(w, c);
            });
        }
        cx.notify();
    }

    fn filter_key(&mut self, e: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        if e.keystroke.modifiers != Modifiers::default() {
            return;
        }
        let p = &mut self.inspector;
        match e.keystroke.key.as_str() {
            "escape" => {
                if let Some(input) = &p.filter {
                    input.update(cx, |f, c| f.set_value("", w, c));
                }
                p.browsing = false;
                self.draft.update(cx, |d, c| d.focus(w, c));
            }
            key @ ("up" | "down") => {
                let query = p.filter_text(cx);
                let last = p.matching(&query).count().saturating_sub(1);
                p.filter_cursor = if key == "up" {
                    p.filter_cursor.saturating_sub(1)
                } else {
                    p.filter_cursor.saturating_add(1)
                }
                .min(last);
                p.filter_scroll.scroll_to_item(p.filter_cursor);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn init_filter(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let filter = cx.new(|cx| InputState::new(w, cx).placeholder("Filter files  ⌘P"));
        cx.subscribe_in(&filter, w, |this, input, event: &InputEvent, w, cx| {
            if !this.files
                || this.inspector.changes.is_some()
                || !this
                    .inspector
                    .filter
                    .as_ref()
                    .is_some_and(|filter| filter.entity_id() == input.entity_id())
            {
                return;
            }
            match event {
                InputEvent::Change => {
                    this.inspector.filter_cursor = 0;
                    this.inspector.filter_scroll.scroll_to_top_of_item(0);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let query = this.inspector.filter_text(cx);
                    let selected = this
                        .inspector
                        .matching(&query)
                        .nth(this.inspector.filter_cursor)
                        .map(|(_, row)| row.clone());
                    if let Some(row) = selected {
                        this.visit_entry(&row, w, cx);
                    }
                }
                _ => {}
            }
        })
        .detach();
        self.inspector.filter = Some(filter);
    }

    fn visit_entry(&mut self, row: &files::Entry, w: &mut Window, cx: &mut Context<Self>) {
        if !row.dir {
            self.open_file(row.path.clone(), w, cx);
        } else if row.depth < files::MAX_DEPTH
            && files::relative_path(&self.inspector.root, &row.path).is_some()
        {
            let set = &mut self.inspector.expanded;
            if !set.remove(&row.path) {
                set.insert(row.path.clone());
            }
            self.refresh_files(cx);
        }
    }

    pub(crate) fn reload_workspace(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.inspector.changes.is_some() {
            self.refresh_changes(cx);
            return;
        }
        self.refresh_files(cx);
        self.load_preview(w, cx);
    }

    pub(crate) fn refresh_files(&mut self, cx: &mut Context<Self>) {
        let p = &mut self.inspector;
        if !self.files || p.root.as_os_str().is_empty() {
            return;
        }
        let root = p.tree_read.start(&p.root);
        let expanded = p.expanded.clone();
        let request = root.clone();
        let task = cx
            .background_executor()
            .spawn(async move { files::tree(&request, &expanded) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let p = &mut this.inspector;
                if !p.tree_read.finish(&root) {
                    return;
                }
                p.filter_cursor = 0;
                match result {
                    Ok(tree) => {
                        p.tree_error.clear();
                        p.tree = tree;
                    }
                    Err(e) => {
                        p.tree = files::Tree::default();
                        p.tree_error = e.to_string();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn open_file(&mut self, path: PathBuf, w: &mut Window, cx: &mut Context<Self>) {
        if !self.files
            || self.inspector.changes.is_some()
            || files::relative_path(&self.inspector.root, &path).is_none()
        {
            return;
        }
        // Never leave keyboard input with a filter hidden by a narrow preview.
        // An asynchronous file read must not steal focus from a new draft.
        if self
            .inspector
            .filter
            .as_ref()
            .is_some_and(|f| f.focus_handle(cx).is_focused(w))
            || self
                .inspector
                .editor
                .as_ref()
                .is_some_and(|e| e.focus_handle(cx).is_focused(w))
        {
            self.focus.focus(w, cx);
        }
        if self.inspector.select_tab(path) {
            self.load_preview(w, cx);
        } else if self.focus.is_focused(w)
            && let Some(editor) = &self.inspector.editor
        {
            editor.update(cx, |e, c| e.focus(w, c));
        }
        cx.notify();
    }

    fn load_preview(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let p = &mut self.inspector;
        p.clear_preview();
        let Some(path) = p.active.as_ref() else {
            return;
        };
        let path = p.preview_read.start(path);
        let root = p.root.clone();
        let request = path.clone();
        let task = cx.background_executor().spawn(async move {
            files::load(&root, &request).map(|text| {
                let details = preview_details(&text);
                (text, details)
            })
        });
        cx.spawn_in(w, async move |this, cx| {
            let value = task.await;
            let _ = this.update_in(cx, |this, w, cx| {
                let p = &mut this.inspector;
                if !p.preview_read.finish(&path) {
                    return;
                }
                match value {
                    Ok((text, details)) => {
                        p.details = details;
                        if !text.is_empty() {
                            p.editor = Some(cx.new(|cx| {
                                EditorState::new(w, cx)
                                    .language(files::language(&path))
                                    .line_number(true)
                                    .soft_wrap(true)
                                    .default_value(text)
                            }));
                            if this.focus.is_focused(w)
                                && p.changes.is_none()
                                && !p.browsing
                                && let Some(editor) = &p.editor
                            {
                                editor.update(cx, |e, c| e.focus(w, c));
                            }
                        }
                    }
                    Err(e) => {
                        p.error = match e.downcast_ref::<std::io::Error>().map(|io| io.kind()) {
                            Some(std::io::ErrorKind::NotFound) => {
                                "File no longer available. Refresh files.".into()
                            }
                            Some(std::io::ErrorKind::PermissionDenied) => {
                                "Unable to read this file.".into()
                            }
                            _ => e.to_string(),
                        };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Deck {
    fn step_tab(&mut self, forward: bool, w: &mut Window, cx: &mut Context<Self>) {
        let p = &self.inspector;
        if let Some(i) = p.tabs.iter().position(|tab| Some(tab) == p.active.as_ref()) {
            let count = p.tabs.len();
            let next = if forward { i + 1 } else { i + count - 1 };
            self.open_file(p.tabs[next % count].clone(), w, cx);
        }
    }

    fn file_tabs(&self, available: f32, cx: &mut Context<Self>) -> Div {
        let p = &self.inspector;
        let mut tabs = line().flex_1().min_w_0().gap_1().overflow_hidden();
        let Some(active) = p.tabs.iter().position(|tab| Some(tab) == p.active.as_ref()) else {
            return tabs
                .gap_2()
                .font_weight(FontWeight::MEDIUM)
                .child(icon("files", 16.))
                .child("Files");
        };
        let range = visible_tabs(p.tabs.len(), active, available);
        let overflow = range.len() < p.tabs.len();
        if overflow {
            tabs = tabs.child(
                tool(
                    "prev-file",
                    "chevron-left",
                    "Previous file",
                    false,
                    cx,
                    |d, w, c| d.step_tab(false, w, c),
                )
                .size(px(24.))
                .flex_shrink_0(),
            );
        }
        for ix in range {
            let path = p.tabs[ix].clone();
            let hint = path
                .strip_prefix(&p.root)
                .unwrap_or(&path)
                .display()
                .to_string();
            let open = path.clone();
            let mut label = column()
                .min_w_0()
                .flex_1()
                .child(div().truncate().child(basename(&path)));
            if let Some(parent) = p.tab_parent(&path) {
                label = label.child(
                    div()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(rgb(MUTED))
                        .child(parent),
                );
            }
            tabs = tabs.child(
                line()
                    .id(("file-tab", ix))
                    .gap_1p5()
                    .pl_2()
                    .pr_1()
                    .h(px(38.))
                    .min_w_0()
                    .max_w(px(192.))
                    .flex_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(ix == active, |s| s.bg(rgb(SELECT)))
                    .when(ix != active, |s| s.hover(|s| s.bg(rgb(HOVER))))
                    .text_color(rgb(if ix == active { TEXT } else { SOFT }))
                    .child(icon("file-code", 14.))
                    .child(label)
                    .child(
                        line()
                            .id(("close-tab", ix))
                            .size(px(21.))
                            .flex_shrink_0()
                            .justify_center()
                            .rounded_md()
                            .hover(|s| s.bg(rgb(BG)))
                            .child(icon("x", 13.))
                            .tooltip(|w, c| Tooltip::new("Close file").build(w, c))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                cx.stop_propagation();
                                if this.inspector.active_path() == Some(&path) {
                                    this.focus.focus(w, cx);
                                }
                                if this.inspector.close_tab(&path) {
                                    this.load_preview(w, cx);
                                }
                                cx.notify();
                            })),
                    )
                    .tooltip(move |w, c| Tooltip::new(hint.clone()).build(w, c))
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.open_file(open.clone(), w, cx)),
                    ),
            );
        }
        if overflow {
            tabs = tabs.child(
                tool(
                    "next-file",
                    "chevron-right",
                    "Next file",
                    false,
                    cx,
                    |d, w, c| d.step_tab(true, w, c),
                )
                .size(px(24.))
                .flex_shrink_0(),
            );
        }
        tabs
    }

    fn file_browser(&self, w: &Window, cx: &mut Context<Self>) -> Div {
        let p = &self.inspector;
        let filter = p.filter.as_ref().unwrap();
        let query = p.filter_text(cx);
        let searching = !query.is_empty();
        let focused = filter.focus_handle(cx).is_focused(w);
        let mut tree = column()
            .id("workspace-files")
            .track_scroll(&p.filter_scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2();
        let mut count = 0;
        for (ix, row) in p.matching(&query) {
            let highlighted = focused && p.filter_cursor == count;
            count += 1;
            let active = p.active.as_ref() == Some(&row.path);
            let opened = p.expanded.contains(&row.path);
            let limited = row.dir && row.depth >= files::MAX_DEPTH;
            let glyph = match (row.dir, opened) {
                (true, _) if limited => "folder",
                (true, true) => "chevron-down",
                (true, false) => "chevron-right",
                _ => "file-code",
            };
            let relative = row.path.strip_prefix(&p.root).unwrap_or(&row.path);
            let hint = if limited {
                "Maximum folder depth reached".to_owned()
            } else {
                relative.display().to_string()
            };
            let indent = if searching {
                0.
            } else {
                row.depth.min(5) as f32 * 11.
            };
            let mut label = column()
                .min_w_0()
                .flex_1()
                .child(div().truncate().child(row.name.clone()));
            if searching {
                let folder = relative
                    .parent()
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .map(|dir| dir.display().to_string())
                    .unwrap_or_else(|| basename(&p.root));
                label = label.child(
                    div()
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(rgb(MUTED))
                        .child(folder),
                );
            }
            let entry = row.clone();
            tree = tree.child(
                line()
                    .id(("entry", ix))
                    .h(px(if searching { 43. } else { 29. }))
                    .flex_shrink_0()
                    .min_w_0()
                    .gap_1p5()
                    .rounded_md()
                    .pl(px(6. + indent))
                    .pr_1()
                    .when(!limited, |s| s.cursor_pointer().hover(|s| s.bg(rgb(HOVER))))
                    .when(highlighted || (active && !focused), |s| s.bg(rgb(SELECT)))
                    .text_color(rgb(if active || highlighted {
                        TEXT
                    } else if limited {
                        MUTED
                    } else {
                        SOFT
                    }))
                    .child(icon(glyph, 14.))
                    .child(label)
                    .tooltip(move |w, c| Tooltip::new(hint.clone()).build(w, c))
                    .on_click(cx.listener(move |this, _, w, cx| this.visit_entry(&entry, w, cx))),
            );
        }
        if count == 0 {
            let message = if p.tree_read.pending() {
                "Loading files…"
            } else if !p.tree_error.is_empty() {
                &p.tree_error
            } else if self.restoring() {
                "Waiting for Cyberdeck…"
            } else if p.root.as_os_str().is_empty() {
                "Choose a project folder"
            } else if searching {
                "No matches in the expanded folders"
            } else {
                "No visible files"
            };
            tree = tree.child(div().p_2().text_color(rgb(MUTED)).child(message.to_owned()));
        }
        let status = if p.tree_read.pending() {
            "Refreshing…".to_owned()
        } else if p.tree.unavailable != 0 {
            format!("{} unavailable", p.tree.unavailable)
        } else if p.tree.limited {
            format!("Limit reached · {count} shown")
        } else if count == 1 {
            "1 item".to_owned()
        } else {
            format!("{count} items")
        };
        column()
            .h_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(rgb(0x171719))
            .child(
                line()
                    .mx_2()
                    .mt_2()
                    .gap_1()
                    .flex_shrink_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(filter).aria_label("Filter visible files"))
                            .on_key_down(cx.listener(Self::filter_key)),
                    )
                    .when(searching, |s| {
                        s.child(
                            tool(
                                "clear-file-filter",
                                "x",
                                "Clear filter",
                                false,
                                cx,
                                |this, w, cx| {
                                    if let Some(input) = &this.inspector.filter {
                                        input.update(cx, |f, cx| f.set_value("", w, cx));
                                    }
                                },
                            )
                            .size(px(24.))
                            .flex_shrink_0(),
                        )
                    }),
            )
            .child(tree)
            .child(
                footer()
                    .child(div().flex_1().truncate().child(status))
                    .when(!p.expanded.is_empty(), |s| {
                        s.child(
                            div()
                                .id("collapse-folders")
                                .cursor_pointer()
                                .flex_shrink_0()
                                .hover(|s| s.text_color(rgb(TEXT)))
                                .child("Collapse all")
                                .on_click(cx.listener(|d, _, _, c| {
                                    d.inspector.expanded.clear();
                                    d.refresh_files(c);
                                })),
                        )
                    }),
            )
    }

    fn source_preview(&self) -> Div {
        let p = &self.inspector;
        let mut pane = column().flex_1().min_w_0().min_h_0().overflow_hidden();
        if let Some(editor) = &p.editor {
            pane = pane.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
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
            let message = if p.preview_read.pending() {
                "Loading preview…"
            } else if !p.error.is_empty() {
                &p.error
            } else if self.restoring() {
                "Waiting for Cyberdeck…"
            } else if p.root.as_os_str().is_empty() {
                "Choose a project folder"
            } else {
                "Empty file"
            };
            pane = pane.child(
                column()
                    .flex_1()
                    .px_4()
                    .gap_3()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(MUTED))
                    .child(icon("file-code", 24.))
                    .child(message.to_owned()),
            );
        }
        if let Some(path) = p.active_path()
            && !p.details.is_empty()
        {
            pane = pane.child(
                footer()
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .child(format!("{}  ·  UTF-8", files::language(path))),
                    )
                    .child(p.details.clone()),
            );
        }
        pane
    }

    fn file_path_bar(&self) -> Div {
        let p = &self.inspector;
        let selected = p
            .active_path()
            .and_then(|path| files::relative_path(&p.root, path));
        let root = basename(&p.root);
        let mut path = if root.is_empty() {
            p.root.display().to_string()
        } else {
            root
        };
        if let Some(parent) = selected
            .and_then(Path::parent)
            .filter(|dir| !dir.as_os_str().is_empty())
        {
            path.push_str(" / ");
            path.push_str(&parent.display().to_string());
        }
        let hint = p.active_path().unwrap_or(&p.root).display().to_string();
        let mut location = line()
            .id("source-path")
            .gap_1p5()
            .min_w_0()
            .flex_1()
            .child(icon("folder", 14.))
            .child(div().min_w_0().truncate().child(path))
            .tooltip(move |w, c| Tooltip::new(hint.clone()).build(w, c));
        if let Some(file) = selected {
            location = location.child(icon("chevron-right", 12.)).child(
                div()
                    .max_w(relative(0.58))
                    .flex_shrink_0()
                    .truncate()
                    .text_color(rgb(TEXT))
                    .child(basename(file)),
            );
        }
        line()
            .h(px(36.))
            .flex_shrink_0()
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(rgb(LINE))
            .text_size(px(12.))
            .text_color(rgb(MUTED))
            .child(location)
            .child(
                line()
                    .gap_1p5()
                    .flex_shrink_0()
                    .child(icon("lock-keyhole", 13.))
                    .child("Read only"),
            )
    }

    fn workspace_files(&self, width: f32, w: &Window, cx: &mut Context<Self>) -> Div {
        let panes = self.inspector.panes(width);
        let mut content = div().flex().flex_1().min_h_0().overflow_hidden();
        if panes != Panes::Files {
            content = content.child(self.source_preview());
        }
        if panes != Panes::Preview {
            let browser = self.file_browser(w, cx);
            content = content.child(if panes == Panes::Split {
                browser
                    .w(px((width * 0.34).clamp(178., 265.)))
                    .flex_shrink_0()
                    .border_l_1()
                    .border_color(rgb(LINE))
            } else {
                browser.flex_1()
            });
        }
        column()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .when(!self.inspector.root.as_os_str().is_empty(), |s| {
                s.child(self.file_path_bar())
            })
            .child(content)
    }

    pub fn workspace(&mut self, width: f32, w: &mut Window, cx: &mut Context<Self>) -> Div {
        if self.inspector.filter.is_none() {
            self.init_filter(w, cx);
        }
        let panes = self.inspector.panes(width);
        let changes = self.inspector.changes.clone();
        let mut toolbar = bar().child(if changes.is_some() {
            line()
                .flex_1()
                .gap_2()
                .font_weight(FontWeight::MEDIUM)
                .child(icon("file-diff", 16.))
                .child("Changes")
        } else {
            self.file_tabs(width - TOOLBAR_SPACE, cx)
        });
        if changes.is_none() && self.inspector.active.is_some() {
            let hint = match panes {
                Panes::Files => "Back to preview",
                Panes::Preview => "Browse files  ⌘P",
                Panes::Split => "Hide file tree",
            };
            toolbar = toolbar.child(tool(
                "tree",
                "folder-tree",
                hint,
                panes != Panes::Preview,
                cx,
                move |d, w, c| {
                    d.inspector.toggle_tree(width);
                    d.focus.focus(w, c);
                },
            ));
        }
        toolbar = toolbar
            .child(tool(
                "toggle-changes",
                if changes.is_some() {
                    "files"
                } else {
                    "file-diff"
                },
                if changes.is_some() {
                    "Back to files  ⇧⌘G"
                } else {
                    "Show local changes  ⇧⌘G"
                },
                false,
                cx,
                Self::toggle_changes,
            ))
            .child(tool(
                "reload",
                "refresh-cw",
                if changes.is_some() {
                    "Refresh local changes"
                } else {
                    "Refresh files and preview"
                },
                false,
                cx,
                Self::reload_workspace,
            ))
            .child(tool(
                "close-files",
                "panel-right-close",
                "Close workspace  ⌘3",
                false,
                cx,
                Self::toggle_files,
            ));

        let body = match changes {
            Some(view) => div().flex_1().min_h_0().overflow_hidden().child(view),
            None => self.workspace_files(width, w, cx),
        };
        column()
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(BG))
            .overflow_hidden()
            .text_size(px(13.))
            .border_l_1()
            .border_color(rgb(LINE))
            .child(toolbar)
            .child(body)
    }
}

fn footer() -> Div {
    line()
        .h(px(29.))
        .px_3()
        .gap_2()
        .flex_shrink_0()
        .border_t_1()
        .border_color(rgb(LINE))
        .text_size(px(11.5))
        .text_color(rgb(MUTED))
}

pub fn basename(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::v1::test;

    fn workspace() -> Workspace {
        Workspace {
            root: PathBuf::from("/project"),
            ..Default::default()
        }
    }

    #[test]
    fn reloading_and_revisiting_a_root_reject_old_results() {
        let mut p = workspace();
        let old_root = p.tree_read.start(&p.root);
        let path = p.root.join("main.rs");
        p.select_tab(path.clone());
        let old_preview = p.preview_read.start(&path);
        // Returning to A after A -> B -> A creates a fresh Workspace with identical paths.
        let mut p = workspace();
        p.select_tab(path.clone());
        let current_tree = p.tree_read.start(&p.root);
        let first = p.preview_read.start(&path);
        let reload = p.preview_read.start(&path);
        assert!(!p.tree_read.finish(&old_root));
        assert!(!p.preview_read.finish(&old_preview));
        assert!(!p.preview_read.finish(&first));
        assert!(p.tree_read.finish(&current_tree));
        assert!(p.preview_read.finish(&reload));
        assert!(!p.preview_read.finish(&reload));
    }

    #[test]
    fn close_reopen_and_hide_invalidate_reads_but_preserve_tab_selection_on_hide() {
        let mut p = workspace();
        let path = p.root.join("a");
        p.select_tab(path.clone());
        let old = p.preview_read.start(&path);
        p.close_tab(&path);
        p.select_tab(path.clone());
        let new = p.preview_read.start(&path);
        assert!(!p.preview_read.finish(&old));
        let tree = p.tree_read.start(&p.root);
        p.suspend();
        assert!(!p.preview_read.finish(&new));
        assert!(!p.tree_read.finish(&tree));
        assert_eq!(p.active_path(), Some(path.as_path()));
    }

    #[test]
    fn tabs_are_unique_and_closing_selects_the_right_then_left_neighbor() {
        let mut p = workspace();
        let [a, b, c, d] = ["a/lib.rs", "b/lib.rs", "file", "other"].map(|s| p.root.join(s));
        for path in [&a, &b, &c, &d, &b] {
            assert!(p.select_tab(path.clone()));
        }
        assert_eq!(p.tabs.len(), 4);
        assert_eq!(p.tab_parent(&a).as_deref(), Some("a"));
        assert_eq!(p.tab_parent(&b).as_deref(), Some("b"));
        assert!(p.tab_parent(&c).is_none());
        let in_flight = p.preview_read.start(&b);
        assert!(!p.select_tab(b.clone()));
        assert!(!p.close_tab(&a));
        assert!(p.preview_read.finish(&in_flight));
        assert!(p.close_tab(&b));
        assert_eq!(p.active_path(), Some(c.as_path()));
        p.select_tab(d.clone());
        assert!(p.close_tab(&d));
        assert_eq!(p.active_path(), Some(c.as_path()));
        assert!(!p.close_tab(&c));
        assert!(p.active_path().is_none());
        assert_eq!(p.panes(640.), Panes::Files);
    }

    #[test]
    fn narrow_browser_returns_to_preview_without_changing_wide_preference() {
        let mut p = workspace();
        let path = p.root.join("src/main.rs");
        assert_eq!(p.panes(340.), Panes::Files);
        assert!(p.select_tab(path.clone()));
        assert_eq!(p.panes(340.), Panes::Preview);
        assert_eq!(p.panes(SPLIT_AT), Panes::Split);
        p.toggle_tree(640.);
        p.toggle_tree(340.);
        assert_eq!(p.panes(340.), Panes::Files);
        assert_eq!(p.panes(640.), Panes::Preview);
        assert!(!p.select_tab(path));
        assert_eq!(p.panes(340.), Panes::Preview);
        p.toggle_tree(640.);
        assert_eq!(p.panes(640.), Panes::Split);
        p.close_tab(&p.root.join("src/main.rs"));
        assert_eq!(p.panes(340.), Panes::Files);
    }

    #[test]
    fn tab_overflow_keeps_the_active_tab_visible_at_all_widths() {
        for available in [160., 208., 380., 570., 1100.] {
            for active in 0..15 {
                let shown = visible_tabs(15, active, available);
                assert!(shown.contains(&active));
                assert!(shown.end <= 15);
            }
        }
        assert_eq!(visible_tabs(9, 8, 208.), 8..9);
        assert_eq!(visible_tabs(3, 1, 420.), 0..3);
    }

    #[test]
    fn filter_matches_components_of_visible_paths_and_retains_row_indices() {
        let mut p = workspace();
        for name in ["main.rs", "Src/main.rs", "other/file.rs"] {
            p.tree.entries.push(files::Entry {
                path: p.root.join(name),
                name: basename(Path::new(name)),
                dir: false,
                depth: name.contains('/') as usize,
            });
        }
        assert_eq!(p.matching("").count(), 3);
        assert_eq!(p.matching("main").count(), 2);
        let hits: Vec<_> = p.matching("src main").map(|(i, _)| i).collect();
        assert_eq!(hits, [1]);
        assert_eq!(p.matching("project").count(), 0);
    }

    #[test]
    fn source_navigation_keeps_the_current_file_on_invalid_input() {
        let mut p = workspace();
        let path = p.root.join("src/main.rs");
        assert!(p.select_tab(path.clone()));
        for invalid in ["/other/file", "/project/../file", "/project/.env", "file"] {
            assert!(!p.select_tab(PathBuf::from(invalid)));
        }
        assert_eq!(p.active_path(), Some(path.as_path()));
        assert_eq!(p.tabs.len(), 1);
        assert_eq!(preview_details(""), "0 lines  ·  0 B");
        assert_eq!(preview_details("λ\n"), "1 line  ·  3 B");
        assert_eq!(preview_details(&"x".repeat(1024)), "1 line  ·  1.0 KiB");
    }
}
