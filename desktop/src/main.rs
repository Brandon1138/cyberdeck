mod changes;
mod delivery;
mod engine;
mod split;
use split::Edge;
mod files;
mod menu;
mod preferences;
mod ui;
#[cfg(feature = "visual-test")]
mod visual;
mod workspace;

use delivery::{Draft, Pending, Receipt};
use engine::{Event, Row, Session, Update};
use gpui::{prelude::*, *};
use gpui_component::{
    Root, Theme, ThemeMode,
    input::{InputEvent, InputState, TextareaState},
};
use menu::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use workspace::Workspace;

fn main() {
    #[cfg(feature = "visual-test")]
    {
        log::set_logger(&visual::Logger).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    }
    gpui_platform::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(|cx| {
            gpui_component::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            menu::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1380.), px(860.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(
                        px(
                            if cfg!(feature = "visual-test")
                                && std::env::var("CYBERDECK_VISUAL_STAGE").as_deref()
                                    == Ok("exercise")
                            {
                                1350.
                            } else {
                                860.
                            },
                        ),
                        px(560.),
                    )),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Cyberdeck".into()),
                        appears_transparent: true,
                        traffic_light_position: Some(point(px(18.), px(18.))),
                    }),
                    ..Default::default()
                },
                |window, cx| {
                    let view = cx.new(|cx| Deck::new(window, cx));
                    cx.new(|cx| Root::new(view, window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}

#[derive(Default)]
struct Launch {
    provider: String,
    effort: String,
    cwd: String,
    write: bool,
    images: Vec<PathBuf>,
}

/// A live adapter reconnects to the broker itself. Only a terminated
/// adapter needs a new process. Neither path retries a write.
#[derive(Debug)]
enum Connection {
    Connecting,
    Online,
    Offline(String),
    Closed(String),
}

impl Connection {
    fn label(&self) -> &'static str {
        match self {
            Self::Connecting => "Connecting…",
            Self::Online => "Connected",
            Self::Offline(_) => "Broker offline",
            Self::Closed(_) => "Adapter closed",
        }
    }

    fn detail(&self) -> &str {
        match self {
            Self::Offline(reason) | Self::Closed(reason) => reason,
            _ => self.label(),
        }
    }
}

struct Deck {
    focus: FocusHandle,
    pipe: engine::Pipe,
    connection: Connection,
    selection_sent: bool,
    replace_history: bool,
    notice: String,
    history_error: String,
    status: String,
    socket: String,
    providers: Vec<engine::Provider>,
    efforts: Vec<String>,
    sessions: BTreeMap<String, Session>,
    views: [Vec<Row>; 3],
    tab: usize,
    selected: Option<String>,
    epoch: u64,
    initialized: bool,
    folded: HashSet<String>,
    events: Vec<Event>,
    transcript: ListState,
    loading: bool,
    split: split::Split,
    preferences: preferences::Preferences,
    sidebar: bool,
    wide: bool,
    files: bool,
    searching: bool,
    inspector: Workspace,
    draft: Entity<TextareaState>,
    query: Entity<InputState>,
    model: Entity<InputState>,
    launch: Launch,
    drafts: HashMap<String, Draft>,
    submission_errors: HashMap<String, String>,
    pending: Option<Pending>,
    uncertain: HashSet<String>,
}

impl Deck {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let draft = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .submit_on_enter(true)
                .placeholder("Write a message…")
        });
        let query = cx.new(|cx| InputState::new(window, cx).placeholder("Search conversations"));
        let model = cx.new(|cx| InputState::new(window, cx).placeholder("Provider default"));
        cx.subscribe_in(&draft, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::PressEnter { shift: false, .. } => this.send(cx),
            InputEvent::Change => {
                if this.status == "Submitted to broker" && !this.draft.read(cx).value().is_empty() {
                    this.status.clear();
                }
                cx.notify();
            }
            _ => {}
        })
        .detach();
        cx.subscribe(&query, |_, _, _: &InputEvent, cx| cx.notify())
            .detach();
        #[cfg(feature = "visual-test")]
        if !cfg!(test) {
            visual::start(window, cx);
        }
        let pipe = Self::connect(window, cx);
        cx.observe_window_activation(window, |d, w, c| {
            if !w.is_window_active() && d.split.dragging.take().is_some() {
                c.notify();
            }
        })
        .detach();
        // Observe the state once so keyboard, mouse and menu changes agree.
        // Saving skips active drags and unchanged layouts.
        cx.observe_self(|this, _| this.save_layout()).detach();
        let preferences = preferences::Preferences::open();
        let layout = preferences.layout();
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            focus,
            pipe,
            connection: Connection::Connecting,
            selection_sent: false,
            replace_history: false,
            notice: String::new(),
            history_error: String::new(),
            status: String::new(),
            socket: String::new(),
            providers: vec![],
            efforts: vec![],
            sessions: BTreeMap::new(),
            views: Default::default(),
            tab: 0,
            selected: None,
            epoch: 0,
            initialized: false,
            folded: HashSet::new(),
            events: vec![],
            transcript: ListState::new(0, ListAlignment::Top, px(800.)),
            loading: false,
            split: split::Split::restore(layout.fleet_splits, layout.workspace_split),
            preferences,
            sidebar: layout.sidebar,
            wide: layout.wide,
            files: layout.workspace,
            searching: false,
            inspector: Workspace::default(),
            draft,
            query,
            model,
            launch: Launch::default(),
            drafts: HashMap::new(),
            submission_errors: HashMap::new(),
            pending: None,
            uncertain: HashSet::new(),
        }
    }

    fn connect(window: &Window, cx: &mut Context<Self>) -> engine::Pipe {
        let (pipe, updates) = engine::launch();
        cx.spawn_in(window, async move |view, cx| {
            while let Ok(update) = updates.recv().await {
                let current = view.update_in(cx, |this, w, cx| {
                    if !updates.belongs_to(&this.pipe) {
                        return false;
                    }
                    this.receive(update, w, cx);
                    true
                });
                if !matches!(current, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        pipe
    }

    /// The only command recreated after adapter loss is the active selection.
    /// Keep confirmed messages visible until a replacement page actually arrives.
    fn reload(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.adapter_closed() {
            self.pipe = Self::connect(w, cx);
            self.connection = Connection::Connecting;
        }
        if self.initialized {
            self.request_selection(true);
        }
        cx.notify();
    }

    fn request_selection(&mut self, preserve: bool) {
        self.epoch += 1;
        self.replace_history = preserve && !self.events.is_empty();
        self.history_error.clear();
        self.selection_sent = !self.adapter_closed()
            && self
                .pipe
                .try_send(json!({
                    "kind": "select", "id": self.selected, "epoch": self.epoch
                }))
                .is_ok();
        self.loading = self.selection_sent && self.selected.is_some();
        if !self.selection_sent {
            self.history_error = "Couldn’t load this conversation. Press ⌘R to retry.".into();
        }
    }

    fn online(&self) -> bool {
        matches!(self.connection, Connection::Online)
    }

    fn adapter_closed(&self) -> bool {
        matches!(self.connection, Connection::Closed(_))
    }

    fn session(&self) -> Option<&Session> {
        self.sessions.get(self.selected.as_ref()?)
    }
    fn key(&self) -> String {
        self.selected.clone().unwrap_or_default()
    }
    fn folder(&self) -> String {
        if self.selected.is_none() {
            self.launch.cwd.clone()
        } else {
            self.session().map(|s| s.cwd.clone()).unwrap_or_default()
        }
    }
    fn save_layout(&mut self) {
        if self.split.dragging.is_some() {
            return;
        }
        let (fleet_splits, workspace_split) = self.split.fractions();
        self.preferences.save_layout(preferences::Layout {
            wide: self.wide,
            sidebar: self.sidebar,
            workspace: self.files,
            fleet_splits,
            workspace_split,
        });
    }

    fn restoring(&self) -> bool {
        !self.initialized && self.preferences.selection().is_some()
    }

    fn select(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        // A temporary fallback on startup must not overwrite a saved choice
        // missing from this snapshot. An explicit selection always can.
        if let Some(id) = &id
            && !self.restoring()
        {
            self.preferences.save_selection(id);
        }
        if self.selected == id && self.initialized {
            if !self.history_error.is_empty() || self.adapter_closed() {
                self.reload(window, cx);
            }
            return;
        }
        if id.is_none() && self.selected.is_some() && self.launch.cwd.is_empty() {
            self.launch.cwd = self.folder();
        }
        let old = self.key();
        let input = self.draft.read(cx);
        let draft = input.value();
        if !draft.is_empty() {
            self.drafts.insert(
                old,
                Draft {
                    body: draft.to_string(),
                    selections: input.selections(),
                },
            );
        }
        self.selected = id;
        self.initialized = true;
        self.events.clear();
        self.transcript.reset(0);
        self.transcript.set_follow_mode(FollowMode::Tail);
        self.request_selection(false);
        self.status = self
            .submission_errors
            .remove(&self.key())
            .unwrap_or_default();
        let draft = self.drafts.remove(&self.key()).unwrap_or_default();
        self.draft.update(cx, |d, cx| {
            d.set_value(draft.body, window, cx);
            d.set_selections(draft.selections, cx);
            // A selected row can unmount the launch model field or an editor.
            // Keep the search field active while stepping through results.
            if !self.searching {
                d.focus(window, cx);
            }
        });
        self.sync_workspace(cx);
        cx.notify();
    }
    fn receive(&mut self, update: Update, w: &mut Window, cx: &mut Context<Self>) {
        match update {
            Update::Hello {
                socket,
                providers,
                efforts,
                ..
            } => {
                self.socket = socket;
                self.providers = providers;
                self.efforts = efforts;
            }
            Update::Offline { message } => {
                self.connection = Connection::Offline(message);
            }
            Update::Closed { message } => {
                self.loading = false;
                self.connection = Connection::Closed(message);
                self.selection_sent = false;
                if let Some(p) = self.pending.take() {
                    self.uncertain.insert(p.key);
                }
            }
            Update::Fleet {
                sessions,
                views,
                projects,
                notice,
            } => {
                self.connection = Connection::Online;
                self.notice = notice.unwrap_or_default();
                self.views = views;
                self.sessions = sessions.into_iter().map(|s| (s.id.clone(), s)).collect();
                if self.launch.cwd.is_empty() {
                    self.launch.cwd = projects.first().cloned().unwrap_or_default();
                }
                if !self.initialized {
                    // Someone may already be composing while the first snapshot
                    // is in flight. Never change its destination underneath them.
                    let composing = !self.draft.read(cx).value().is_empty()
                        || !self.launch.provider.is_empty()
                        || !self.model.read(cx).value().is_empty()
                        || !self.launch.images.is_empty();
                    let first = initial_selection(
                        self.preferences.selection(),
                        &self.sessions,
                        &self.views,
                        composing,
                    );
                    if let Some(id) = &first {
                        // Prefer Live, then History, then the Unread projection.
                        self.tab = [0, 2, 1]
                            .into_iter()
                            .find(|&tab| {
                                self.views[tab].iter().any(|r| r.depth > 0 && &r.key == id)
                            })
                            .unwrap_or(0);
                    }
                    self.select(first, w, cx);
                }
                self.sync_workspace(cx);
            }
            Update::Page {
                id,
                epoch,
                events,
                more,
            } if epoch == self.epoch && Some(&id) == self.selected.as_ref() => {
                // Output-only pages advance the adapter cursor without adding chat rows.
                // A reload, error recovery or loading transition still needs a redraw.
                if events.is_empty()
                    && !self.replace_history
                    && self.history_error.is_empty()
                    && self.loading == more
                {
                    return;
                }
                self.history_error.clear();
                self.loading = more;
                if std::mem::take(&mut self.replace_history) {
                    self.events.clear();
                    self.transcript.reset(0);
                    self.transcript.set_follow_mode(FollowMode::Tail);
                }
                let start = self.events.len();

                self.events.extend(events);
                if self.events.len() > start {
                    self.transcript
                        .splice(start..start, self.events.len() - start);
                }
            }
            Update::HistoryError { id, epoch, message }
                if epoch == self.epoch && Some(&id) == self.selected.as_ref() =>
            {
                self.loading = false;
                self.history_error = message;
            }
            Update::Result {
                id,
                message,
                unknown,
            } => {
                let Some(p) = self.pending.take() else { return };
                let here = p.key == self.key();
                let receipt = p.receipt(id, message, unknown);
                if matches!(receipt, Receipt::Unconfirmed(_)) {
                    self.uncertain.insert(p.key.clone());
                }
                match receipt {
                    Receipt::Accepted(id) => {
                        if p.key.is_empty() && p.images == self.launch.images {
                            self.launch.images.clear();
                        }
                        if !here {
                            p.clear_saved_draft(&mut self.drafts);
                        } else if self.draft.read(cx).value().as_ref() == p.body {
                            self.draft.update(cx, |d, cx| d.set_value("", w, cx));
                            self.preferences.save_selection(&id);
                            if p.key.is_empty() {
                                self.tab = 0;
                                self.select(Some(id), w, cx);
                            }
                            self.transcript.set_follow_mode(FollowMode::Tail);
                            self.status = "Submitted to broker".into();
                        }
                    }
                    Receipt::Rejected(error) | Receipt::Unconfirmed(error) => {
                        if here {
                            self.status = error;
                        } else {
                            self.submission_errors.insert(p.key, error);
                        }
                    }
                }
            }
            Update::Notice { message } => self.status = message,
            _ => return,
        }
        cx.notify();
    }

    fn provider(&self) -> Option<&engine::Provider> {
        self.providers.iter().find(|p| p.id == self.launch.provider)
    }

    fn hold(&self) -> Option<&'static str> {
        if !self.online() {
            return Some(self.connection.label());
        }
        if !self.selection_sent {
            return Some("Press ⌘R to reload before sending.");
        }
        if let Some(p) = &self.pending {
            return Some(if p.key == self.key() {
                "Submitting…"
            } else {
                "Finishing a submission in another conversation…"
            });
        }
        if self.uncertain.contains(&self.key()) {
            return Some("Delivery uncertain. Check the conversation before retrying.");
        }
        if self.selected.is_some() {
            match self.session() {
                Some(s) => s.hold(),
                None => Some("Session unavailable"),
            }
        } else if self.launch.cwd.is_empty() {
            Some("Choose a project folder")
        } else if self.provider().is_none() {
            Some("Choose a provider")
        } else if !self.launch.write && self.provider().is_some_and(|p| !p.read_only) {
            Some("This provider requires workspace write access")
        } else {
            None
        }
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        let body = self.draft.read(cx).value().to_string();
        if self.hold().is_some() || body.trim().is_empty() {
            return;
        }
        let request = if let Some(s) = self.session() {
            json!({"kind":"submit","id":s.id,"generation":s.generation,"message":body})
        } else {
            let form = &self.launch;
            let mut start = json!({"kind":"start","message":body,"provider":form.provider,"cwd":form.cwd,
                "sandbox":if form.write {"workspace-write"}else{"read-only"},"images":form.images});
            let model = self.model.read(cx).value();
            if !model.trim().is_empty() {
                start["model"] = Value::from(model.trim());
            }
            if !form.effort.is_empty() {
                start["effort"] = Value::from(form.effort.clone());
            }
            start
        };
        if self.pipe.try_send(request).is_ok() {
            self.status.clear();
            self.pending = Some(Pending {
                key: self.key(),
                body,
                images: if self.selected.is_none() {
                    self.launch.images.clone()
                } else {
                    Vec::new()
                },
            });
        } else {
            self.status = "CLI adapter unavailable · Draft retained".into();
        }
        cx.notify();
    }
}

fn initial_selection(
    saved: Option<&str>,
    sessions: &BTreeMap<String, Session>,
    views: &[Vec<Row>; 3],
    composing: bool,
) -> Option<String> {
    if composing {
        return None;
    }
    saved
        .filter(|id| sessions.contains_key(*id))
        .map(str::to_owned)
        .or_else(|| {
            views[0]
                .iter()
                .find(|r| r.depth > 0 && sessions.contains_key(&r.key))
                .map(|r| r.key.clone())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::v1::test;

    #[test]
    fn only_a_confirmed_destination_can_replace_the_empty_startup_view() {
        let session = |id: &str| {
            (
                id.to_owned(),
                Session {
                    id: id.into(),
                    ..Default::default()
                },
            )
        };
        let sessions = BTreeMap::from([session("live"), session("archived")]);
        let row = |id: &str, depth| Row {
            key: id.into(),
            label: None,
            depth,
        };
        let views = [
            vec![row("project", 0), row("stale", 1), row("live", 1)],
            vec![],
            vec![row("archived", 1)],
        ];
        let restore = |saved, composing| initial_selection(saved, &sessions, &views, composing);
        assert_eq!(
            restore(Some("archived"), false).as_deref(),
            Some("archived")
        );
        assert_eq!(restore(Some("missing"), false).as_deref(), Some("live"));
        assert_eq!(restore(None, false).as_deref(), Some("live"));
        assert_eq!(restore(Some("archived"), true), None);
        assert_eq!(restore(None, true), None);
        assert_eq!(
            initial_selection(None, &BTreeMap::new(), &views, false),
            None
        );
    }
}
