mod engine;
mod split;
use split::Edge;
mod files;
mod ui;
#[cfg(feature = "visual-test")]
mod visual;
mod workspace;

use engine::{Event, Row, Session, Update};
use gpui::{prelude::*, *};
use gpui_component::{
    Root, Theme, ThemeMode,
    input::{InputEvent, InputState, TextareaState},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use workspace::Workspace;

actions!(
    deck,
    [
        Quit,
        NewChat,
        Find,
        ToggleFiles,
        ToggleFleet,
        Compact,
        Wide,
        Next,
        Previous,
        FocusComposer
    ]
);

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
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            cx.bind_keys([
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("cmd-w", Quit, None),
                KeyBinding::new("cmd-n", NewChat, None),
                KeyBinding::new("cmd-k", Find, None),
                KeyBinding::new("cmd-1", Compact, None),
                KeyBinding::new("cmd-2", Wide, None),
                KeyBinding::new("cmd-3", ToggleFiles, None),
                KeyBinding::new("cmd-b", ToggleFleet, None),
                KeyBinding::new("alt-cmd-up", Previous, None),
                KeyBinding::new("alt-cmd-down", Next, None),
                KeyBinding::new("cmd-l", FocusComposer, None),
            ]);
            cx.set_menus(vec![
                Menu {
                    disabled: false,
                    name: "Cyberdeck".into(),
                    items: vec![MenuItem::action("Quit Cyberdeck", Quit)],
                },
                Menu {
                    disabled: false,
                    name: "File".into(),
                    items: vec![
                        MenuItem::action("New conversation", NewChat),
                        MenuItem::action("Search Fleet", Find),
                    ],
                },
                Menu {
                    disabled: false,
                    name: "View".into(),
                    items: vec![
                        MenuItem::action("Conversation", Compact),
                        MenuItem::action("Wide Fleet", Wide),
                        MenuItem::action("Toggle workspace", ToggleFiles),
                        MenuItem::action("Toggle Fleet", ToggleFleet),
                        MenuItem::action("Next session", Next),
                        MenuItem::action("Previous session", Previous),
                        MenuItem::action("Focus composer", FocusComposer),
                    ],
                },
            ]);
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
struct Pending {
    key: String,
    body: String,
}

struct Deck {
    pipe: engine::Pipe,
    online: bool,
    diagnostic: String,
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
    sidebar: bool,
    wide: bool,
    files: bool,
    searching: bool,
    inspector: Workspace,
    draft: Entity<TextareaState>,
    query: Entity<InputState>,
    model: Entity<InputState>,
    launch: Launch,
    drafts: HashMap<String, String>,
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
            InputEvent::Change => cx.notify(),
            _ => {}
        })
        .detach();
        cx.subscribe(&query, |_, _, _: &InputEvent, cx| cx.notify())
            .detach();
        #[cfg(feature = "visual-test")]
        visual::start(window, cx);
        let (pipe, updates) = engine::launch();
        cx.spawn_in(window, async move |view, cx| {
            while let Ok(update) = updates.recv().await {
                if view
                    .update_in(cx, |this, w, cx| this.receive(update, w, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        draft.update(cx, |d, cx| d.focus(window, cx));
        Self {
            pipe,
            online: false,
            diagnostic: "Connecting to Cyberdeck…".into(),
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
            split: split::Split::default(),
            sidebar: true,
            wide: false,
            files: false,
            searching: false,
            inspector: Workspace::default(),
            draft,
            query,
            model,
            launch: Launch::default(),
            drafts: HashMap::new(),
            pending: None,
            uncertain: HashSet::new(),
        }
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
    fn saved_selection(&self) -> Option<PathBuf> {
        let dir = PathBuf::from(std::env::var_os("HOME")?)
            .join("Library/Application Support/Cyberdeck Desktop");
        // Scope the last selected conversation to this broker. Store no transcript.
        let name = match std::env::var_os("CYBERDECK_BROKER_SOCKET") {
            Some(socket) => {
                use std::hash::{DefaultHasher, Hash, Hasher};
                let mut hash = DefaultHasher::new();
                socket.hash(&mut hash);
                format!("selection-{:016x}", hash.finish())
            }
            None => "selection".into(),
        };
        Some(dir.join(name))
    }
    fn select(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected == id && self.initialized {
            return;
        }
        if id.is_none() && self.selected.is_some() && self.launch.cwd.is_empty() {
            self.launch.cwd = self.folder();
        }
        let old = self.key();
        self.drafts
            .insert(old, self.draft.read(cx).value().to_string());
        self.selected = id;
        self.epoch += 1;
        self.initialized = true;
        self.events.clear();
        self.transcript.reset(0);
        self.transcript.set_follow_mode(FollowMode::Tail);
        self.loading = self.selected.is_some();
        self.history_error.clear();
        self.status.clear();
        let value = self.drafts.remove(&self.key()).unwrap_or_default();
        self.draft
            .update(cx, |d, cx| d.set_value(value, window, cx));
        if self
            .pipe
            .try_send(json!({"kind":"select","id":self.selected,"epoch":self.epoch}))
            .is_err()
        {
            self.history_error = "Unable to switch sessions. Reconnect Desktop.".into();
        }
        if let (Some(file), Some(id)) = (self.saved_selection(), &self.selected) {
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(file, id);
        }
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
                self.online = false;
                self.diagnostic = message;
            }
            Update::Closed { message } => {
                self.online = false;
                self.diagnostic = message;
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
                self.online = true;
                self.notice = notice.unwrap_or_default();
                self.views = views;
                self.sessions = sessions.into_iter().map(|s| (s.id.clone(), s)).collect();
                if self.launch.cwd.is_empty() {
                    self.launch.cwd = projects.first().cloned().unwrap_or_default();
                }
                if !self.initialized {
                    let saved = self
                        .saved_selection()
                        .and_then(|p| std::fs::read_to_string(p).ok())
                        .filter(|id| self.sessions.contains_key(id));
                    let first = saved.or_else(|| {
                        self.views[0]
                            .iter()
                            .find(|r| r.depth > 0)
                            .map(|r| r.key.clone())
                    });
                    if let Some(id) = &first
                        && !self.views[0].iter().any(|r| &r.key == id)
                    {
                        self.tab = 2;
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
                self.history_error.clear();
                self.loading = more;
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
                if let Some(id) = id {
                    if p.key == self.key() {
                        if self.draft.read(cx).value().as_ref() == p.body {
                            self.draft.update(cx, |d, cx| d.set_value("", w, cx));
                        }
                        self.select(Some(id), w, cx);
                        self.transcript.set_follow_mode(FollowMode::Tail);
                    } else {
                        self.drafts.remove(&p.key);
                    }
                    if p.key.is_empty() {
                        self.launch.images.clear();
                    }
                    self.status = "Submitted to broker".into();
                } else {
                    if unknown {
                        self.uncertain.insert(p.key);
                    }
                    self.status = message.unwrap_or_else(|| "Submission failed".into());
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
        if !self.online {
            return Some("Broker offline");
        }
        if self.pending.is_some() {
            return Some("Submitting…");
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
            });
        } else {
            self.status = "CLI adapter unavailable · Draft retained".into();
        }
        cx.notify();
    }
}
