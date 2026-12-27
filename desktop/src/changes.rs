//! Read-only view of the uncommitted work in the selected folder.
//! Git runs without a shell, the network, the user's configuration, or any program the repository
//! names. Everything it prints is untrusted text, bounded before it is parsed or drawn.
use crate::{files, ui::*};
use anyhow::{Context as _, Result, bail, ensure};
use gpui::{prelude::*, *};
use gpui_component::{
    diff::{Diff, DiffFile, DiffFileStatus, DiffParseOptions, DiffState},
    scroll::Scrollbar,
    tooltip::Tooltip,
};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    io::{self, Read},
    ops::Range,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

const GIT: &str = "/usr/bin/git";
const TIMEOUT: Duration = Duration::from_secs(15);
const STATUS_BYTES: usize = 1024 * 1024;
const DIFF_BYTES: usize = 512 * 1024;
const SMALL_BYTES: usize = 64 * 1024;
const MAX_CHANGES: usize = 2000;
const MAX_LINES: usize = 20_000;
const MAX_COLUMNS: usize = 4000;

/// These beat the repository's own configuration. Git reads them from the environment, so a key
/// can hold any character without being parsed as an argument.
static OVERRIDES: [(&str, &str); 7] = [
    ("core.hooksPath", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("core.sshCommand", "/usr/bin/false"),
    ("core.attributesFile", "/dev/null"),
    ("core.bigFileThreshold", "16m"),
    ("credential.helper", ""),
    ("submodule.recurse", "false"),
];

type Setting = (OsString, OsString);

struct Output {
    bytes: Vec<u8>,
    clipped: bool,
    success: bool,
    error: String,
}

impl Output {
    fn checked(self) -> Result<Self> {
        if !self.success && !self.clipped {
            let reason = self.error.lines().last().unwrap_or_default();
            bail!("Git could not read this folder. {}", label(reason));
        }
        Ok(self)
    }
}

/// Blocks for at most `TIMEOUT` and keeps at most `limit` bytes. Call it off the main thread.
fn git(dir: &Path, settings: &[Setting], args: &[&OsStr], limit: usize) -> Result<Output> {
    let mut command = Command::new(GIT);
    command
        .env_clear()
        .envs([
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/dev/null"),
            ("LC_ALL", "C"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_ATTR_NOSYSTEM", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_OPTIONAL_LOCKS", "0"),
            // A partial clone would otherwise download the blobs a diff needs.
            ("GIT_NO_LAZY_FETCH", "1"),
            ("GIT_ALLOW_PROTOCOL", ""),
        ])
        .env(
            "GIT_CONFIG_COUNT",
            (OVERRIDES.len() + settings.len()).to_string(),
        );
    let fixed = OVERRIDES
        .iter()
        .map(|(key, value)| (OsStr::new(key), OsStr::new(value)));
    let found = settings
        .iter()
        .map(|(key, value)| (key.as_os_str(), value.as_os_str()));
    for (ix, (key, value)) in fixed.chain(found).enumerate() {
        command
            .env(format!("GIT_CONFIG_KEY_{ix}"), key)
            .env(format!("GIT_CONFIG_VALUE_{ix}"), value);
    }
    let mut child = command
        .args(["--no-pager", "--literal-pathspecs", "-C"])
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Git is unavailable")?;
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let errors = thread::spawn(move || {
        let mut text = vec![];
        let _ = (&mut stderr).take(2048).read_to_end(&mut text);
        // Keep draining. A full or closed pipe would stall or kill Git over mere warnings.
        let _ = io::copy(&mut stderr, &mut io::sink());
        text
    });
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = vec![];
        let read = stdout.take(limit as u64 + 1).read_to_end(&mut bytes);
        let _ = send.send(read.map(|_| bytes));
    });
    let read = receive.recv_timeout(TIMEOUT);
    let clipped = matches!(&read, Ok(Ok(bytes)) if bytes.len() > limit);
    if clipped || !matches!(&read, Ok(Ok(_))) {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let Ok(read) = read else {
        bail!("Git took too long to answer.");
    };
    let mut bytes = read?;
    bytes.truncate(limit);
    Ok(Output {
        bytes,
        clipped,
        success: status.success(),
        error: String::from_utf8_lossy(&errors.join().unwrap_or_default()).into_owned(),
    })
}

fn words<const N: usize>(args: [&str; N]) -> [&OsStr; N] {
    args.map(OsStr::new)
}

struct Repo {
    top: PathBuf,
    /// The selected folder, which can sit below the top of the repository.
    scope: PathBuf,
    settings: Vec<Setting>,
}

impl Repo {
    fn open(root: &Path) -> Result<Option<Self>> {
        ensure!(root.is_absolute(), "Choose an absolute workspace path.");
        files::open_directory(root).context("Choose a workspace without symbolic links.")?;
        let scope = root.canonicalize().context("This folder is unavailable")?;
        let args = words(["rev-parse", "--show-toplevel"]);
        let found = git(&scope, &[], &args, SMALL_BYTES)?;
        if !found.success && found.error.contains("not a git repository") {
            return Ok(None);
        }
        let mut top = found.checked()?.bytes;
        if top.last() == Some(&b'\n') {
            top.pop();
        }
        let top = PathBuf::from(OsString::from_vec(top));
        // `core.worktree` can point a repository at any folder on the disk.
        ensure!(
            top.is_absolute() && scope.starts_with(&top),
            "This repository keeps its files in another folder."
        );
        // Comparing a working file runs the repository's clean filter. Blank every one it defines.
        // Include one key from OVERRIDES so a configuration without filters
        // is still a successful query. macOS can print unrelated warnings to
        // stderr even on success. A real failure must never enable Git drivers.
        let args = words([
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^(filter\.|core\.fsmonitor$)",
        ]);
        let listed = git(&scope, &[], &args, SMALL_BYTES)?;
        ensure!(
            !listed.clipped,
            "This repository defines too many Git filters to inspect."
        );
        ensure!(
            listed.success,
            "Git could not read this repository's configuration."
        );
        Ok(Some(Self {
            top,
            scope,
            settings: blank_filters(&listed.bytes),
        }))
    }

    fn git(&self, args: &[&OsStr], limit: usize) -> Result<Output> {
        git(&self.top, &self.settings, args, limit)?.checked()
    }
}

/// Turns `filter.<name>.<key>` records into settings that leave the filter with nothing to run.
fn blank_filters(keys: &[u8]) -> Vec<Setting> {
    let names: BTreeSet<&[u8]> = keys
        .split(|byte| *byte == 0)
        .filter_map(|key| key.strip_prefix(b"filter."))
        .filter_map(|key| Some(&key[..key.iter().rposition(|byte| *byte == b'.')?]))
        .collect();
    let mut settings = vec![];
    for name in names {
        for (key, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            let key = [&b"filter."[..], name, b".", key.as_bytes()].concat();
            settings.push((OsString::from_vec(key), value.into()));
        }
    }
    settings
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Added,
    Modified,
    Deleted,
    Retyped,
    Conflict,
    Untracked,
}

impl Kind {
    fn mark(self) -> (&'static str, &'static str, u32) {
        match self {
            Kind::Added => ("A", "Added", ADDED),
            Kind::Modified => ("M", "Modified", EDITED),
            Kind::Deleted => ("D", "Deleted", REMOVED),
            Kind::Retyped => ("T", "Type changed", EDITED),
            Kind::Conflict => ("!", "Merge conflict", REMOVED),
            Kind::Untracked => ("U", "Untracked", ADDED),
        }
    }
}

#[derive(Clone, Debug)]
struct Change {
    /// Relative to the top of the repository.
    path: PathBuf,
    kind: Kind,
    staged: bool,
    unstaged: bool,
}

impl Change {
    /// A path deleted from the index and then recreated is listed once for each.
    fn same(&self, other: &Self) -> bool {
        self.path == other.path && (self.kind == Kind::Untracked) == (other.kind == Kind::Untracked)
    }
    fn stage(&self) -> Option<&'static str> {
        match (self.staged, self.unstaged) {
            (true, false) => Some("Staged"),
            (true, true) => Some("Partly staged"),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct Snapshot {
    branch: String,
    /// Path from the repository top to the selected project.
    prefix: PathBuf,
    /// The commit the list was taken against, or `None` before the first commit.
    head: Option<String>,
    changes: Vec<Change>,
    clipped: bool,
}

/// `None` when the folder does not belong to a repository.
fn inspect(root: &Path) -> Result<Option<Snapshot>> {
    let Some(repo) = Repo::open(root)? else {
        return Ok(None);
    };
    let inside = repo.scope.strip_prefix(&repo.top)?;
    let scope = if inside.as_os_str().is_empty() {
        Path::new(".")
    } else {
        inside
    };
    let mut args = words([
        "status",
        "--porcelain=v2",
        "-z",
        "--branch",
        "--no-ahead-behind",
        "--no-renames",
        "--untracked-files=all",
        // Looking inside a submodule starts a second Git without these overrides.
        "--ignore-submodules=all",
        "--",
    ])
    .to_vec();
    args.push(scope.as_os_str());
    let output = repo.git(&args, STATUS_BYTES)?;
    let mut snapshot = parse_status(&output.bytes, output.clipped);
    snapshot.prefix = inside.to_owned();
    Ok(Some(snapshot))
}

impl Snapshot {
    fn source_path(&self, root: &Path, change: &Change) -> Option<PathBuf> {
        if change.kind == Kind::Deleted || change.path.as_os_str().as_bytes().ends_with(b"/") {
            return None;
        }
        let relative = change.path.strip_prefix(&self.prefix).ok()?;
        if !relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return None;
        }
        let file = root.join(relative);
        files::relative_path(root, &file)?;
        Some(file)
    }
}

fn parse_status(bytes: &[u8], clipped: bool) -> Snapshot {
    let mut snapshot = Snapshot {
        clipped,
        ..Default::default()
    };
    // Bytes after the last terminator are a record cut in half.
    let end = bytes.iter().rposition(|byte| *byte == 0).unwrap_or(0);
    let mut records = bytes[..end].split(|byte| *byte == 0);
    while let Some(record) = records.next() {
        if let Some(header) = record.strip_prefix(b"# ") {
            let header = String::from_utf8_lossy(header);
            if let Some(name) = header.strip_prefix("branch.head ") {
                snapshot.branch = label(name);
            } else if let Some(id) = header.strip_prefix("branch.oid ") {
                snapshot.head = (id != "(initial)").then(|| id.to_owned());
            }
            continue;
        }
        let fields = match record.first() {
            Some(b'1') => 9,
            Some(b'2') => 10,
            Some(b'u') => 11,
            Some(b'?') => 2,
            _ => continue,
        };
        if fields == 10 {
            // A rename carries its original path as a record of its own.
            records.next();
        }
        let Some(path) = record.splitn(fields, |byte| *byte == b' ').nth(fields - 1) else {
            continue;
        };
        if snapshot.changes.len() == MAX_CHANGES {
            snapshot.clipped = true;
            break;
        }
        let index = record.get(2).copied().unwrap_or(b'.');
        let tree = record.get(3).copied().unwrap_or(b'.');
        let either = |state| index == state || tree == state;
        let kind = match fields {
            2 => Kind::Untracked,
            11 => Kind::Conflict,
            _ if either(b'D') => Kind::Deleted,
            _ if either(b'A') => Kind::Added,
            _ if either(b'T') => Kind::Retyped,
            _ => Kind::Modified,
        };
        let tracked = !matches!(kind, Kind::Untracked | Kind::Conflict);
        snapshot.changes.push(Change {
            path: PathBuf::from(OsStr::from_bytes(path)),
            kind,
            staged: tracked && index != b'.',
            unstaged: tracked && tree != b'.',
        });
    }
    snapshot
}

struct Document {
    /// Compared on refresh, so an unchanged diff keeps its scroll position and selection.
    patch: String,
    files: Vec<DiffFile>,
    clipped: bool,
}

/// The selected file against `head`, with staged and unstaged edits combined.
fn read_diff(root: &Path, change: &Change, head: Option<&str>) -> Result<Document> {
    let repo = Repo::open(root)?.context("This folder is no longer a Git repository")?;
    // The repository root may have changed since status ran, including
    // when the selected project is itself a subfolder.
    ensure!(
        change
            .path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
            && repo.top.join(&change.path).starts_with(&repo.scope),
        "File is outside this workspace. Refresh changes."
    );
    if change.kind == Kind::Untracked {
        return untracked(&repo, &change.path);
    }
    let base = match head {
        Some(id) => id.to_owned(),
        None => {
            // Standard input is empty, so this names the empty tree in the repository's own hash.
            let args = words(["hash-object", "-t", "tree", "--stdin"]);
            let output = repo.git(&args, SMALL_BYTES)?;
            String::from_utf8(output.bytes)?.trim().to_owned()
        }
    };
    let mut args = words([
        "diff-index",
        "-p",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
        "-U3",
        "--inter-hunk-context=0",
        "--ignore-submodules=all",
        "--submodule=short",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        &base,
        "--",
    ])
    .to_vec();
    args.push(change.path.as_os_str());
    let output = repo.git(&args, DIFF_BYTES)?;
    document(&String::from_utf8_lossy(&output.bytes), output.clipped)
}

/// Git has no record of the file, so its contents become one added hunk.
fn untracked(repo: &Repo, path: &Path) -> Result<Document> {
    ensure!(
        !path.as_os_str().as_bytes().ends_with(b"/"),
        "This folder is a separate Git repository."
    );
    let file = repo.top.join(path);
    files::open_directory(file.parent().context("Missing parent folder")?)
        .context("This folder is unavailable. Refresh changes.")?;
    let text = if file.symlink_metadata()?.is_symlink() {
        // Show where the link points. Following it could leave the workspace.
        file.read_link()?.to_string_lossy().into_owned()
    } else {
        files::load(&repo.scope, &file)?
    };
    let name = label(&path.to_string_lossy());
    let mut patch = format!("--- /dev/null\n+++ b/{name}\n");
    if !text.is_empty() {
        let count = text.split_inclusive('\n').count();
        patch.push_str(&format!("@@ -0,0 +1,{count} @@\n"));
        for line in text.split_inclusive('\n') {
            patch.push('+');
            patch.push_str(line);
        }
        if !text.ends_with('\n') {
            patch.push_str("\n\\ No newline at end of file\n");
        }
    }
    document(&patch, false)
}

fn document(text: &str, clipped: bool) -> Result<Document> {
    let (patch, clipped) = clean(text, clipped);
    let options = DiffParseOptions::new().truncated_hunks(clipped);
    let mut files =
        DiffFile::parse_with(&patch, options).context("This diff cannot be displayed")?;
    // Git can print a bare header for a file whose timestamp changed but whose contents did not.
    files.retain(|file| {
        file.status() != DiffFileStatus::Modified
            || file.is_binary()
            || file.additions() + file.deletions() > 0
            || file
                .extended_headers()
                .iter()
                .any(|header| !header.starts_with("index "))
    });
    Ok(Document {
        patch,
        files,
        clipped,
    })
}

/// Bounds the rows and columns that will be laid out, and makes invisible characters visible.
fn clean(text: &str, mut clipped: bool) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    for (ix, line) in text.split_inclusive('\n').enumerate() {
        let Some(line) = line.strip_suffix('\n').filter(|_| ix < MAX_LINES) else {
            clipped = true;
            break;
        };
        // The viewer marks changed line endings itself, so leave a final CR alone.
        let (line, ending) = match line.strip_suffix('\r') {
            Some(line) => (line, "\r\n"),
            None => (line, "\n"),
        };
        let mut rest = line.chars();
        out.extend(rest.by_ref().take(MAX_COLUMNS).map(visible));
        if rest.next().is_some() {
            clipped = true;
            out.push('…');
        }
        out.push_str(ending);
    }
    (out, clipped)
}

/// Terminal escapes and bidirectional controls can make source read as something it is not.
fn visible(c: char) -> char {
    match c {
        '\t' => c,
        '\0'..='\x1f' => char::from_u32(0x2400 + c as u32).unwrap_or('\u{fffd}'),
        '\x7f' => '\u{2421}',
        '\u{80}'..='\u{9f}'
        | '\u{61c}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{2028}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}' => '\u{fffd}',
        _ => c,
    }
}

/// Text for a single line, such as a path, a branch, or a Git message.
fn label(text: &str) -> String {
    text.chars()
        .map(|c| if c == '\t' { '\u{2409}' } else { visible(c) })
        .collect()
}

const ADDED: u32 = 0x82e6bc;
const EDITED: u32 = 0xf4c082;
const REMOVED: u32 = 0xf29b9b;
const ROW: f32 = 28.;
const ROWS: usize = 8;

/// Fills the element that holds it, so give that element a bounded height.
pub struct Changes {
    root: PathBuf,
    snapshot: Option<Snapshot>,
    message: SharedString,
    selected: Option<Change>,
    patch: String,
    diff: Option<Entity<DiffState>>,
    diff_message: SharedString,
    clipped: bool,
    list: UniformListScrollHandle,
    focus: FocusHandle,
    // Replacing a task drops the one before it, so an older answer never arrives late.
    status_task: Option<Task<()>>,
    diff_task: Option<Task<()>>,
}

/// The workspace performs a fresh read with its normal descriptor and size checks.
pub(crate) struct OpenSource(pub PathBuf);
impl EventEmitter<OpenSource> for Changes {}

impl Changes {
    #[cfg(feature = "visual-test")]
    pub(crate) fn showing(&self, path: &str, contained: &str) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|s| s.path == Path::new(path))
            && self.diff.is_some()
            && self.patch.contains(contained)
    }

    pub(crate) fn focus_list(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            root: PathBuf::new(),
            snapshot: None,
            message: "Choose a project folder".into(),
            selected: None,
            patch: String::new(),
            diff: None,
            diff_message: SharedString::default(),
            clipped: false,
            list: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            status_task: None,
            diff_task: None,
        }
    }

    /// Shows `root` and reads its changes again. Call it when the view opens, when the selected
    /// folder changes, and to refresh.
    pub fn show(&mut self, root: &Path, cx: &mut Context<Self>) {
        if self.root != root {
            self.root = root.to_owned();
            self.snapshot = None;
            self.clear_diff();
        }
        if self.root.as_os_str().is_empty() {
            self.status_task = None;
            self.message = "Choose a project folder".into();
            cx.notify();
            return;
        }
        if self.snapshot.is_none() {
            self.message = "Reading changes…".into();
        }
        let root = self.root.clone();
        let task = cx
            .background_executor()
            .spawn(async move { inspect(&root) });
        self.status_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| this.receive(result, cx));
        }));
        cx.notify();
    }

    fn receive(&mut self, result: Result<Option<Snapshot>>, cx: &mut Context<Self>) {
        cx.notify();
        let snapshot = match result {
            Ok(Some(snapshot)) => snapshot,
            other => {
                self.message = match other {
                    Err(error) => error.to_string().into(),
                    Ok(_) => "This folder is not in a Git repository".into(),
                };
                self.snapshot = None;
                self.clear_diff();
                return;
            }
        };
        let kept = self
            .selected
            .as_ref()
            .and_then(|old| snapshot.changes.iter().find(|change| change.same(old)))
            .cloned();
        let next = kept.clone().or_else(|| snapshot.changes.first().cloned());
        self.message = "No uncommitted changes".into();
        self.snapshot = Some(snapshot);
        if kept.is_none() {
            self.clear_diff();
        }
        if let Some(change) = next {
            self.load(change, cx);
        }
    }

    fn clear_diff(&mut self) {
        self.selected = None;
        self.patch.clear();
        self.diff = None;
        self.diff_message = SharedString::default();
        self.clipped = false;
        self.diff_task = None;
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(change) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.changes.get(ix))
            .cloned()
        else {
            return;
        };
        if self.selected.as_ref().is_some_and(|old| old.same(&change)) {
            return;
        }
        self.clear_diff();
        self.list.scroll_to_item(ix, ScrollStrategy::Nearest);
        self.load(change, cx);
        cx.notify();
    }

    fn step(&mut self, down: bool, cx: &mut Context<Self>) {
        let Some((snapshot, selected)) = self.snapshot.as_ref().zip(self.selected.as_ref()) else {
            return;
        };
        let current = snapshot
            .changes
            .iter()
            .position(|change| change.same(selected))
            .unwrap_or(0);
        let next = if down {
            current + 1
        } else {
            current.saturating_sub(1)
        };
        self.select(next, cx);
    }

    fn load(&mut self, change: Change, cx: &mut Context<Self>) {
        if self.diff.is_none() {
            self.diff_message = "Reading diff…".into();
        }
        self.selected = Some(change.clone());
        let root = self.root.clone();
        let head = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.head.clone());
        let task = cx
            .background_executor()
            .spawn(async move { read_diff(&root, &change, head.as_deref()) });
        self.diff_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(document) => this.display(document, cx),
                    Err(error) => {
                        this.patch.clear();
                        this.diff = None;
                        this.clipped = false;
                        this.diff_message = error.to_string().into();
                    }
                }
                cx.notify();
            });
        }));
    }

    fn display(&mut self, document: Document, cx: &mut Context<Self>) {
        self.clipped = document.clipped;
        if document.files.is_empty() {
            self.patch.clear();
            self.diff = None;
            self.diff_message = "Same contents as the last commit".into();
        } else if self.diff.is_none() || self.patch != document.patch {
            self.patch = document.patch;
            self.diff = Some(cx.new(|cx| DiffState::new(document.files, cx)));
        }
    }

    fn row(&self, ix: usize, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let change = self.snapshot.as_ref()?.changes.get(ix)?;
        let selected = self.selected.as_ref().is_some_and(|old| old.same(change));
        let (letter, meaning, color) = change.kind.mark();
        let path = label(&change.path.to_string_lossy());
        // A separate repository inside this one ends in a slash.
        let split = path.trim_end_matches('/').rfind('/').map_or(0, |at| at + 1);
        let (folder, name) = path.split_at(split);
        let hint: SharedString = format!("{meaning} · {path}").into();
        Some(
            line()
                .id(("change", ix))
                .role(Role::ListBoxOption)
                .aria_label(hint.clone())
                .aria_selected(selected)
                .w_full()
                .h(px(ROW))
                .px_2()
                .gap_2()
                .rounded_md()
                .cursor_pointer()
                .text_color(rgb(if selected { TEXT } else { SOFT }))
                .when(selected, |s| s.bg(rgb(SELECT)))
                .when(!selected, |s| s.hover(|s| s.bg(rgb(HOVER))))
                .child(
                    div()
                        .w(px(13.))
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(color))
                        .child(letter),
                )
                .child(div().max_w(relative(0.7)).truncate().child(name.to_owned()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(rgb(MUTED))
                        .child(folder.trim_end_matches('/').to_owned()),
                )
                .when_some(change.stage(), |s, stage| {
                    s.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.))
                            .text_color(rgb(MUTED))
                            .child(stage),
                    )
                })
                .tooltip(move |w, c| Tooltip::new(hint.clone()).build(w, c))
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.focus.focus(w, cx);
                    this.select(ix, cx);
                })),
        )
    }

    fn summary(&self) -> Div {
        let mut summary = line()
            .h(px(41.))
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(LINE))
            .px_3()
            .gap_2()
            .text_color(rgb(MUTED));
        if let Some(snapshot) = &self.snapshot {
            let count = snapshot.changes.len();
            let branch = match &snapshot.head {
                Some(id) if snapshot.branch == "(detached)" => {
                    format!("Detached at {}", id.get(..8).unwrap_or(id))
                }
                _ => snapshot.branch.clone(),
            };
            summary = summary
                .child(icon("git-branch", 15.))
                .child(div().truncate().text_color(rgb(SOFT)).child(branch))
                .child(
                    div()
                        .flex_shrink_0()
                        .child(match (count, snapshot.clipped) {
                            (0, _) => String::new(),
                            (1, false) => "1 uncommitted file".into(),
                            (_, false) => format!("{count} uncommitted files"),
                            (_, true) => format!("First {count} uncommitted files"),
                        }),
                );
        }
        summary
            .child(div().flex_1())
            .child(icon("lock-keyhole", 13.))
            .child(div().flex_shrink_0().child("Read only"))
    }

    fn list(&self, count: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        // Half a row past the last one shows that the list continues.
        let rows = if count > ROWS {
            ROWS as f32 + 0.5
        } else {
            count as f32
        };
        div()
            .id("changes")
            .role(Role::ListBox)
            .aria_label("Changed files")
            .relative()
            .flex_shrink_0()
            .w_full()
            .h(px(rows * ROW + 8.))
            .max_h(relative(0.4))
            .p_1()
            .child(
                uniform_list(
                    "change-rows",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range.filter_map(|ix| this.row(ix, cx)).collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.list)
                .size_full(),
            )
            .child(Scrollbar::vertical(&self.list))
    }

    fn source_path(&self) -> Option<PathBuf> {
        self.snapshot
            .as_ref()?
            .source_path(&self.root, self.selected.as_ref()?)
    }

    fn detail(&self, cx: &mut Context<Self>) -> Div {
        let mut path = SharedString::default();
        if let Some(change) = &self.selected {
            path = label(&change.path.to_string_lossy()).into();
        }
        let mut header = line()
            .h(px(34.))
            .flex_shrink_0()
            .border_t_1()
            .border_b_1()
            .border_color(rgb(LINE))
            .px_3()
            .gap_2()
            .text_size(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis_start()
                    .text_color(rgb(SOFT))
                    .child(path),
            );
        if let Some(path) = self.source_path() {
            header = header.child(
                line()
                    .id("preview-change")
                    .size(px(25.))
                    .flex_shrink_0()
                    .justify_center()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(HOVER)))
                    .child(icon("file-code", 15.))
                    .tooltip(|w, c| Tooltip::new("Preview file  ↵").build(w, c))
                    .on_click(cx.listener(move |this, _, _, c| {
                        if this.source_path().as_ref() == Some(&path) {
                            c.emit(OpenSource(path.clone()));
                        }
                    })),
            );
        }
        let pane = column().flex_1().min_h_0().w_full();
        let Some(diff) = &self.diff else {
            return pane
                .child(header)
                .child(notice("file-diff", self.diff_message.clone()));
        };
        let files = diff.read(cx).files();
        let added: usize = files.iter().map(DiffFile::additions).sum();
        let removed: usize = files.iter().map(DiffFile::deletions).sum();
        // Counts from part of a diff would be wrong, so the notice below replaces them.
        if !self.clipped && added + removed > 0 {
            header = header
                .child(div().text_color(rgb(ADDED)).child(format!("+{added}")))
                .child(div().text_color(rgb(REMOVED)).child(format!("−{removed}")));
        }
        pane.child(header)
            .child(
                div().flex_1().min_h_0().w_full().child(
                    Diff::new(diff)
                        .header_visible(false)
                        .soft_wrap(true)
                        .size_full()
                        .bg(rgb(BG))
                        .font_family("Menlo")
                        .text_size(px(12.)),
                ),
            )
            .when(self.clipped, |s| {
                s.child(
                    div()
                        .flex_shrink_0()
                        .border_t_1()
                        .border_color(rgb(LINE))
                        .px_3()
                        .py_2()
                        .text_size(px(12.))
                        .text_color(rgb(MUTED))
                        .child("Large diff · Long lines or later changes are cut off"),
                )
            })
    }
}

fn notice(image: &str, message: SharedString) -> Div {
    column()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .gap_3()
        .px_4()
        .text_center()
        .text_color(rgb(MUTED))
        .child(icon(image, 28.))
        .child(message)
}

impl Render for Changes {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.changes.len());
        let view = column()
            .id("changes-view")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, w, cx| {
                if event.keystroke.modifiers.modified() || !this.focus.is_focused(w) {
                    return;
                }
                let down = match event.keystroke.key.as_str() {
                    "enter" => {
                        if let Some(path) = this.source_path() {
                            cx.stop_propagation();
                            cx.emit(OpenSource(path));
                        }
                        return;
                    }
                    "down" => true,
                    "up" => false,
                    _ => return,
                };
                cx.stop_propagation();
                this.step(down, cx);
            }))
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(BG))
            .text_size(px(13.))
            .child(self.summary());
        if count == 0 {
            view.child(notice("git-branch", self.message.clone()))
        } else {
            view.child(self.list(count, cx)).child(self.detail(cx))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::v1::test;
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
    };

    /// A disposable repository. Its Git obeys the repository's configuration, unlike ours.
    struct Fixture(PathBuf);

    impl Fixture {
        fn folder() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let name = format!(
                "cyberdeck-changes-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
        fn repository() -> Self {
            let fixture = Self::folder();
            assert!(fixture.git(&["init", "-q", "-b", "main"]));
            fixture
        }
        fn git(&self, args: &[&str]) -> bool {
            Command::new(GIT)
                .env_clear()
                .envs([
                    ("PATH", "/usr/bin:/bin"),
                    ("HOME", "/dev/null"),
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ])
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        }
        fn write(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fn commit(&self) {
            assert!(self.git(&["add", "-A"]));
            assert!(self.git(&["commit", "-q", "-m", "Save"]));
        }
        fn read(&self) -> Snapshot {
            inspect(&self.0).unwrap().unwrap()
        }
        fn diff(&self, snapshot: &Snapshot, path: &str) -> Result<Document> {
            let change = find(snapshot, path);
            read_diff(&self.0, change, snapshot.head.as_deref())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn find<'a>(snapshot: &'a Snapshot, path: &str) -> &'a Change {
        snapshot
            .changes
            .iter()
            .find(|change| change.path == Path::new(path))
            .unwrap_or_else(|| panic!("{path} is missing from {snapshot:?}"))
    }

    #[test]
    fn status_records_keep_odd_paths_and_drop_a_partial_one() {
        let bytes = b"# branch.oid abc\0# branch.head ma\x1bin\0\
            1 .M N... 100644 100644 100644 a a two words\nand a line\0\
            1 AM N... 000000 100644 100644 0 b both\0\
            2 R. N... 100644 100644 100644 a a R100 new\0old\0\
            u UU N... 100644 100644 100644 100644 a b c fight\0\
            ? loose file\0? cut in ha";
        let snapshot = parse_status(bytes, true);
        assert_eq!(snapshot.head.as_deref(), Some("abc"));
        assert_eq!(snapshot.branch, "ma\u{241b}in");
        let rows: Vec<_> = snapshot
            .changes
            .iter()
            .map(|c| (c.path.to_str().unwrap(), c.kind, c.stage()))
            .collect();
        assert_eq!(
            rows,
            [
                ("two words\nand a line", Kind::Modified, None),
                ("both", Kind::Added, Some("Partly staged")),
                ("new", Kind::Modified, Some("Staged")),
                ("fight", Kind::Conflict, None),
                ("loose file", Kind::Untracked, None),
            ]
        );
        assert!(parse_status(b"", false).changes.is_empty());
    }

    #[test]
    fn status_list_is_bounded() {
        let bytes = b"? file\0".repeat(MAX_CHANGES + 1);
        let snapshot = parse_status(&bytes, false);
        assert_eq!(snapshot.changes.len(), MAX_CHANGES);
        assert!(snapshot.clipped);
    }

    #[test]
    fn filter_names_survive_dots_and_equals_signs() {
        let settings = blank_filters(b"filter.a.b=c.clean\0filter.a.b=c.required\0filter.stray\0");
        let keys: Vec<_> = settings.iter().map(|(k, _)| k.to_str().unwrap()).collect();
        assert_eq!(
            keys,
            [
                "filter.a.b=c.clean",
                "filter.a.b=c.smudge",
                "filter.a.b=c.process",
                "filter.a.b=c.required"
            ]
        );
    }

    #[test]
    fn diff_text_is_bounded_and_shows_hidden_characters() {
        let (text, clipped) = clean("a\u{202e}b\x1b[31m\tc\rd\r\n", false);
        assert_eq!(text, "a\u{fffd}b\u{241b}[31m\tc\u{240d}d\r\n");
        assert!(!clipped);
        assert_eq!(clean("whole\npart", true), ("whole\n".into(), true));

        let (text, clipped) = clean(&format!("{}\n", "x".repeat(MAX_COLUMNS + 1)), false);
        assert_eq!(text.chars().count(), MAX_COLUMNS + 2);
        assert!(clipped);

        let count = MAX_LINES + 5;
        let patch = format!(
            "--- /dev/null\n+++ b/big\n@@ -0,0 +1,{count} @@\n{}",
            "+x\n".repeat(count)
        );
        let document = document(&patch, false).unwrap();
        assert!(document.clipped);
        assert_eq!(document.files[0].additions(), MAX_LINES - 3);
    }

    #[test]
    fn git_output_is_bounded() {
        let fixture = Fixture::repository();
        for ix in 0..20 {
            fixture.write(&format!("file-{ix}"), "text\n");
        }
        let args = words(["status", "--porcelain=v2", "-z", "--untracked-files=all"]);
        let output = git(&fixture.0, &[], &args, 40).unwrap();
        assert!(output.clipped);
        assert_eq!(output.bytes.len(), 40);
    }

    #[test]
    fn lists_and_diffs_each_kind_of_change() {
        let fixture = Fixture::repository();
        fixture.write("edit.txt", "one\ntwo\n");
        fixture.write("gone.txt", "bye\n");
        fixture.write("back.txt", "same\n");
        fixture.commit();
        assert!(fixture.read().changes.is_empty());

        fixture.write("edit.txt", "one\n-- 2\n");
        fs::remove_file(fixture.0.join("gone.txt")).unwrap();
        fixture.write("staged.txt", "new\n");
        fixture.write("back.txt", "other\n");
        assert!(fixture.git(&["add", "staged.txt", "back.txt"]));
        fixture.write("back.txt", "same\n");
        fixture.write("loose [1].txt", "a\nb");
        fixture.write("empty.txt", "");
        fixture.write("data.bin", "a\0b");
        std::os::unix::fs::symlink("/etc/hosts", fixture.0.join("link")).unwrap();

        let snapshot = fixture.read();
        assert_eq!(snapshot.branch, "main");
        assert_eq!(find(&snapshot, "staged.txt").stage(), Some("Staged"));
        for (path, kind, status, added, removed) in [
            ("edit.txt", Kind::Modified, DiffFileStatus::Modified, 1, 1),
            ("gone.txt", Kind::Deleted, DiffFileStatus::Deleted, 0, 1),
            ("staged.txt", Kind::Added, DiffFileStatus::Added, 1, 0),
            (
                "loose [1].txt",
                Kind::Untracked,
                DiffFileStatus::Added,
                2,
                0,
            ),
            ("empty.txt", Kind::Untracked, DiffFileStatus::Added, 0, 0),
            ("link", Kind::Untracked, DiffFileStatus::Added, 1, 0),
        ] {
            assert_eq!(find(&snapshot, path).kind, kind, "{path}");
            let document = fixture.diff(&snapshot, path).unwrap();
            let [file] = &document.files[..] else {
                panic!("{path} has {} files", document.files.len());
            };
            let found = (file.status(), file.additions(), file.deletions());
            assert_eq!(found, (status, added, removed), "{path}");
            assert!(!document.clipped);
        }
        // The link's own target is shown, never the file behind it.
        let link = fixture.diff(&snapshot, "link").unwrap();
        assert!(link.patch.contains("+/etc/hosts\n"));
        // Staged and working edits cancel out.
        let back = fixture.diff(&snapshot, "back.txt").unwrap();
        assert!(back.files.is_empty());
        assert!(fixture.diff(&snapshot, "data.bin").is_err());
    }

    #[test]
    fn repository_programs_never_run_and_the_index_is_untouched() {
        let fixture = Fixture::repository();
        fixture.write("edit.txt", "one\n");
        fixture.write("touched.txt", "same\n");
        fixture.commit();
        fixture.write("edit.txt", "two\n");
        // Identical contents with a new timestamp would normally make Git rewrite its index.
        fs::remove_file(fixture.0.join("touched.txt")).unwrap();
        fixture.write("touched.txt", "same\n");
        fixture.write(".gitattributes", "* filter=tr.ap=x diff=trap\n");
        let evidence = Fixture::folder();
        let trap = |name: &str| format!("touch '{}'; cat", evidence.0.join(name).display());
        for (key, name) in [
            ("filter.tr.ap=x.clean", "clean"),
            ("diff.trap.command", "command"),
            ("diff.trap.textconv", "textconv"),
            ("diff.external", "external"),
            ("core.fsmonitor", "fsmonitor"),
        ] {
            assert!(fixture.git(&["config", key, &trap(name)]));
        }
        assert!(fixture.git(&["config", "filter.tr.ap=x.required", "true"]));
        let index = fs::read(fixture.0.join(".git/index")).unwrap();

        let snapshot = fixture.read();
        assert!(
            !snapshot
                .changes
                .iter()
                .any(|c| c.path.ends_with("touched.txt"))
        );
        let document = fixture.diff(&snapshot, "edit.txt").unwrap();
        assert!(document.patch.contains("-one\n+two\n"));
        assert_eq!(fs::read_dir(&evidence.0).unwrap().count(), 0);
        assert_eq!(fs::read(fixture.0.join(".git/index")).unwrap(), index);

        // The same repository does run them under an ordinary Git.
        fixture.git(&["diff"]);
        assert!(fs::read_dir(&evidence.0).unwrap().count() > 0);
    }

    #[test]
    fn only_the_selected_folder_is_listed() {
        let fixture = Fixture::repository();
        fixture.write("outside.txt", "a\n");
        fixture.write("inner/inside.txt", "a\n");
        fixture.commit();
        fixture.write("outside.txt", "b\n");
        fixture.write("inner/inside.txt", "b\n");
        let inner = fixture.0.join("inner");
        let snapshot = inspect(&inner).unwrap().unwrap();
        assert_eq!(snapshot.changes.len(), 1);
        let change = find(&snapshot, "inner/inside.txt");
        assert_eq!(
            snapshot.source_path(&inner, change),
            Some(inner.join("inside.txt"))
        );
        let document = read_diff(&inner, change, snapshot.head.as_deref()).unwrap();
        assert_eq!(document.files[0].additions(), 1);
    }

    #[test]
    fn preview_actions_only_target_visible_paths_in_the_selected_project() {
        let snapshot = Snapshot {
            prefix: "src".into(),
            ..Default::default()
        };
        let root = Path::new("/example/src");
        let mut change = Change {
            path: "src/main.rs".into(),
            kind: Kind::Modified,
            staged: false,
            unstaged: true,
        };
        assert_eq!(
            snapshot.source_path(root, &change),
            Some(root.join("main.rs"))
        );
        change.kind = Kind::Deleted;
        assert_eq!(snapshot.source_path(root, &change), None);
        change.kind = Kind::Untracked;
        for path in [
            "src",
            "src/.env",
            "src/.hidden/config",
            "src/../other",
            "src/a/",
            "next/main.rs",
            "/src/file",
        ] {
            change.path = path.into();
            assert_eq!(snapshot.source_path(root, &change), None, "{path}");
        }
    }

    #[test]
    fn works_before_the_first_commit_and_outside_a_repository() {
        let fixture = Fixture::repository();
        fixture.write("first.txt", "a\n");
        assert!(fixture.git(&["add", "first.txt"]));
        let snapshot = fixture.read();
        assert_eq!(snapshot.head, None);
        let document = fixture.diff(&snapshot, "first.txt").unwrap();
        assert_eq!(document.files[0].additions(), 1);

        assert!(inspect(&Fixture::folder().0).unwrap().is_none());
        assert!(inspect(Path::new("relative")).is_err());
    }

    #[test]
    fn a_repository_cannot_point_at_another_folder() {
        let fixture = Fixture::repository();
        let elsewhere = Fixture::folder();
        let target = elsewhere.0.to_str().unwrap();
        assert!(fixture.git(&["config", "core.worktree", target]));
        assert!(inspect(&fixture.0).is_err());
    }

    #[test]
    fn merge_conflicts_show_the_working_file() {
        let fixture = Fixture::repository();
        fixture.write("fight.txt", "base\n");
        fixture.commit();
        assert!(fixture.git(&["checkout", "-q", "-b", "side"]));
        fixture.write("fight.txt", "side\n");
        fixture.commit();
        assert!(fixture.git(&["checkout", "-q", "main"]));
        fixture.write("fight.txt", "main\n");
        fixture.commit();
        assert!(!fixture.git(&["merge", "side"]));
        let snapshot = fixture.read();
        assert_eq!(find(&snapshot, "fight.txt").kind, Kind::Conflict);
        let document = fixture.diff(&snapshot, "fight.txt").unwrap();
        assert!(document.patch.contains("+<<<<<<< "));
    }
}
