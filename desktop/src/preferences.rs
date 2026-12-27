//! Window layout and the last selected session ID, scoped to one broker.
//! These are view hints. The broker decides which sessions exist. Never store
//! prompts, transcripts, drafts, names or project paths here.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    ffi::{CStr, CString, OsStr},
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const VERSION: u64 = 1;
const BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Layout {
    pub wide: bool,
    pub sidebar: bool,
    pub workspace: bool,
    /// Fleet share of the window. Compact, compact with workspace, wide, wide
    /// with workspace, as indexed by `Split`. None keeps the preset.
    pub fleet_splits: [Option<f32>; 4],
    pub workspace_split: Option<f32>,
}
impl Default for Layout {
    fn default() -> Self {
        Self {
            wide: false,
            sidebar: true,
            workspace: false,
            fleet_splits: [None; 4],
            workspace_split: None,
        }
    }
}
impl Layout {
    /// A drag can end outside the window. `Split` still applies its own minimums.
    fn sane(mut self) -> Self {
        let fraction = |share: Option<f32>| {
            share
                .filter(|share| share.is_finite())
                .map(|share| share.clamp(0., 1.))
        };
        self.fleet_splits = self.fleet_splits.map(fraction);
        self.workspace_split = fraction(self.workspace_split);
        self
    }
}

/// A missing path keeps that preference in memory for this run.
pub struct Preferences {
    layout_file: Option<PathBuf>,
    selection_file: Option<PathBuf>,
    layout: Layout,
    selection: Option<String>,
}

impl Preferences {
    pub fn open() -> Self {
        if cfg!(test) {
            return Self::at(None, None);
        }
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .map(|home| home.join("Library/Application Support/Cyberdeck Desktop"));
        let socket = std::env::var_os("CYBERDECK_BROKER_SOCKET");
        Self::at(dir, socket.as_deref())
    }

    fn at(dir: Option<PathBuf>, socket: Option<&OsStr>) -> Self {
        let place = dir.zip(scope(socket));
        let mut layout_file = place
            .as_ref()
            .map(|(dir, scope)| dir.join(format!("layout{scope}.json")));
        let selection_file = place.map(|(dir, scope)| dir.join(format!("selection{scope}")));
        let layout = match layout_file.as_deref().map(read_layout) {
            Some(Stored::Current(layout)) => layout,
            Some(Stored::Newer) => {
                // Leave a later version's file alone when an older app runs.
                layout_file = None;
                Layout::default()
            }
            Some(Stored::Unusable) | None => Layout::default(),
        };
        let selection = selection_file
            .as_deref()
            .and_then(|file| read(file).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|id| is_session_id(id));
        Self {
            layout_file,
            selection_file,
            layout,
            selection,
        }
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }
    /// Unconfirmed until the ID appears in a Fleet snapshot from the broker.
    pub fn selection(&self) -> Option<&str> {
        self.selection.as_deref()
    }

    /// Cheap when nothing changed. A failed write is retried on the next change.
    pub fn save_layout(&mut self, layout: Layout) {
        let layout = layout.sane();
        if layout == self.layout {
            return;
        }
        self.layout = layout;
        if let Some(file) = &self.layout_file {
            report(file, encode(layout).and_then(|bytes| replace(file, &bytes)));
        }
    }
    pub fn save_selection(&mut self, id: &str) {
        if !is_session_id(id) || self.selection.as_deref() == Some(id) {
            return;
        }
        self.selection = Some(id.into());
        if let Some(file) = &self.selection_file {
            report(file, replace(file, id.as_bytes()));
        }
    }
}

/// The names already used for `selection`, so existing choices carry over.
/// The adapter refuses a socket that is not absolute, so nothing is stored for it.
fn scope(socket: Option<&OsStr>) -> Option<String> {
    let Some(socket) = socket else {
        return Some(String::new());
    };
    Path::new(socket).is_absolute().then(|| {
        let mut hash = DefaultHasher::new();
        socket.hash(&mut hash);
        format!("-{:016x}", hash.finish())
    })
}

fn is_session_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, byte)| match i {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

enum Stored {
    Current(Layout),
    Newer,
    Unusable,
}
fn read_layout(file: &Path) -> Stored {
    let Some(value) = read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return Stored::Unusable;
    };
    match value.get("version").and_then(Value::as_u64) {
        Some(VERSION) => serde_json::from_value::<Layout>(value)
            .map_or(Stored::Unusable, |layout| Stored::Current(layout.sane())),
        Some(version) if version > VERSION => Stored::Newer,
        _ => Stored::Unusable,
    }
}
fn encode(layout: Layout) -> io::Result<Vec<u8>> {
    let mut value = serde_json::to_value(layout)?;
    value["version"] = VERSION.into();
    Ok(serde_json::to_vec(&value)?)
}

// Keep the support directory open across creation, write and rename. Replacing
// it with a link after the check cannot redirect any of those operations.
fn location(file: &Path, create: bool) -> io::Result<(fs::File, CString)> {
    let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if create {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(dir)?;
    Ok((directory, CString::new(name.as_encoded_bytes())?))
}

fn open_at(dir: &fs::File, name: &CStr, create: bool) -> io::Result<fs::File> {
    let flags = libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | libc::O_CLOEXEC
        | libc::O_NOCTTY
        | if create {
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL
        } else {
            libc::O_RDONLY
        };
    // SAFETY: name is a single NUL-terminated component, dir is borrowed, mode
    // is supplied for O_CREAT, and we take ownership of only a successful fd.
    unsafe {
        let fd = libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600 as libc::c_int);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(fs::File::from_raw_fd(fd))
    }
}

fn read(file: &Path) -> io::Result<Vec<u8>> {
    let (dir, name) = location(file, false)?;
    let file = open_at(&dir, &name, false)?;
    let mut bytes = vec![];
    if file.metadata()?.is_file() {
        file.take(BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 <= BYTES {
            return Ok(bytes);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "Not a preference file",
    ))
}

fn replace(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let (dir, name) = location(file, true)?;
    for attempt in 0..32 {
        let temporary = CString::new(format!(
            ".{}.{}.{}.tmp",
            name.to_string_lossy(),
            std::process::id(),
            attempt
        ))?;
        let mut out = match open_at(&dir, &temporary, true) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => result?,
        };
        let fd = dir.as_raw_fd();
        let result = out.write_all(bytes).and_then(|()| {
            // SAFETY: both names are live C strings relative to the same open directory.
            if unsafe { libc::renameat(fd, temporary.as_ptr(), fd, name.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
        if result.is_err() {
            // SAFETY: only remove a temporary file we created, never a pre-existing path.
            unsafe { libc::unlinkat(fd, temporary.as_ptr(), 0) };
        }
        return result;
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn report(file: &Path, result: io::Result<()>) {
    if let Err(error) = result {
        log::warn!("Unable to save {}: {error}", file.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsString,
        os::unix::fs::{PermissionsExt, symlink},
        sync::atomic::{AtomicUsize, Ordering},
    };

    const ONE: &str = "0b6f3a52-6a55-4c0e-9d5b-0d6f4f2f7a11";
    const TWO: &str = "7c1d2e3f-1111-4222-8333-944455556666";

    /// Private directory for one test. Nothing here reads HOME or a real broker.
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            loop {
                let dir = std::env::temp_dir().join(format!(
                    "cyberdeck-preferences-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => return Self(dir),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("test directory: {e}"),
                }
            }
        }
        fn support(&self) -> PathBuf {
            self.0.join("support")
        }
        fn open(&self, socket: Option<&str>) -> Preferences {
            Preferences::at(Some(self.support()), socket.map(OsStr::new))
        }
        /// Place raw bytes where the default broker's layout is read.
        fn plant(&self, bytes: &str) -> PathBuf {
            fs::create_dir_all(self.support()).unwrap();
            let file = self.support().join("layout.json");
            fs::write(&file, bytes).unwrap();
            file
        }
        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(self.support())
                .map(|files| {
                    files
                        .map(|f| f.unwrap().file_name().into_string().unwrap())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn arranged() -> Layout {
        Layout {
            wide: true,
            sidebar: false,
            workspace: true,
            fleet_splits: [None, Some(0.22), Some(0.42), None],
            workspace_split: Some(0.37),
        }
    }

    #[test]
    fn first_run_uses_presets_and_writes_nothing() {
        let temp = Temp::new();
        let mut preferences = temp.open(None);
        assert_eq!(preferences.layout(), Layout::default());
        assert!(preferences.layout().sidebar);
        assert_eq!(preferences.selection(), None);
        preferences.save_layout(Layout::default());
        assert!(!temp.support().exists());
    }

    #[test]
    fn each_broker_restores_its_own_window() {
        let temp = Temp::new();
        let (a, b) = (Some("/tmp/a.sock"), Some("/tmp/b.sock"));
        let mut preferences = temp.open(a);
        preferences.save_layout(arranged());
        preferences.save_selection(ONE);
        temp.open(b).save_selection(TWO);

        assert_eq!(temp.open(a).layout(), arranged());
        assert_eq!(temp.open(a).selection(), Some(ONE));
        assert_eq!(temp.open(b).layout(), Layout::default());
        assert_eq!(temp.open(b).selection(), Some(TWO));
        assert_eq!(temp.open(None).layout(), Layout::default());
        assert_eq!(temp.open(None).selection(), None);
    }

    #[test]
    fn an_unchanged_window_does_not_overwrite_another() {
        let temp = Temp::new();
        let mut idle = temp.open(None);
        temp.open(None).save_layout(arranged());
        idle.save_layout(idle.layout());
        assert_eq!(temp.open(None).layout(), arranged());
    }

    #[test]
    fn clearing_a_split_is_restored_as_the_preset() {
        let temp = Temp::new();
        temp.open(None).save_layout(arranged());
        temp.open(None).save_layout(Layout {
            workspace_split: None,
            ..arranged()
        });
        let layout = temp.open(None).layout();
        assert_eq!(layout.workspace_split, None);
        assert_eq!(layout.fleet_splits, arranged().fleet_splits);
    }

    #[test]
    fn damaged_layouts_fall_back_and_can_be_replaced() {
        let long = format!(r#"{{"version":1,"wide":true,"x":"{}"}}"#, "x".repeat(5000));
        for bytes in [
            "",
            "{",
            "null",
            "[1]",
            r#"{"wide":true}"#,
            r#"{"version":0,"wide":true}"#,
            r#"{"version":1,"wide":"yes"}"#,
            r#"{"version":1,"wide":true,"fleetSplits":[0.5]}"#,
            long.as_str(),
        ] {
            let temp = Temp::new();
            temp.plant(bytes);
            let mut preferences = temp.open(None);
            assert_eq!(preferences.layout(), Layout::default(), "{bytes:.60}");
            preferences.save_layout(arranged());
            assert_eq!(temp.open(None).layout(), arranged(), "{bytes:.60}");
        }
    }

    #[test]
    fn missing_fields_use_defaults_and_extra_fields_are_ignored() {
        let temp = Temp::new();
        temp.plant(r#"{"version":1,"wide":true,"later":{"a":1}}"#);
        assert_eq!(
            temp.open(None).layout(),
            Layout {
                wide: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_newer_layout_survives_an_older_app() {
        let temp = Temp::new();
        let newer = r#"{"version":2,"wide":{"mode":"new"}}"#;
        let file = temp.plant(newer);
        let mut preferences = temp.open(None);
        assert_eq!(preferences.layout(), Layout::default());
        preferences.save_layout(arranged());
        assert_eq!(preferences.layout(), arranged());
        assert_eq!(fs::read_to_string(file).unwrap(), newer);
        // Selection has its own unversioned file and still works.
        preferences.save_selection(ONE);
        assert_eq!(temp.open(None).selection(), Some(ONE));
    }

    #[test]
    fn fractions_are_bounded_on_read_and_write() {
        let temp = Temp::new();
        temp.plant(r#"{"version":1,"fleetSplits":[-0.5,1e300,1,null],"workspaceSplit":1.5}"#);
        let layout = temp.open(None).layout();
        assert_eq!(layout.fleet_splits, [Some(0.), None, Some(1.), None]);
        assert_eq!(layout.workspace_split, Some(1.));

        let mut preferences = temp.open(None);
        preferences.save_layout(Layout {
            fleet_splits: [Some(f32::NAN), Some(-2.), Some(0.3), Some(f32::INFINITY)],
            workspace_split: Some(2.),
            ..Default::default()
        });
        let layout = temp.open(None).layout();
        assert_eq!(layout, preferences.layout());
        assert_eq!(layout.fleet_splits, [None, Some(0.), Some(0.3), None]);
        assert_eq!(layout.workspace_split, Some(1.));
    }

    #[test]
    fn selection_keeps_the_existing_file_name_and_format() {
        let temp = Temp::new();
        let socket = OsString::from("/private/tmp/cd-desk-x/broker.sock");
        let mut hash = DefaultHasher::new();
        socket.hash(&mut hash);
        let old = format!("selection-{:016x}", hash.finish());
        fs::create_dir(temp.support()).unwrap();
        fs::write(temp.support().join(&old), ONE).unwrap();
        fs::write(temp.support().join("selection"), TWO).unwrap();

        let mut preferences = temp.open(socket.to_str());
        assert_eq!(preferences.selection(), Some(ONE));
        assert_eq!(temp.open(None).selection(), Some(TWO));
        preferences.save_selection(TWO);
        let bytes = fs::read_to_string(temp.support().join(old)).unwrap();
        assert_eq!(bytes, TWO);
    }

    #[test]
    fn only_session_ids_are_stored_as_a_selection() {
        let temp = Temp::new();
        let mut preferences = temp.open(None);
        preferences.save_selection(ONE);
        for text in [
            "",
            "Please review the private roadmap",
            "../../selection",
            "0b6f3a52-6a55-4c0e-9d5b-0d6f4f2f7a11\n",
            "0b6f3a52x6a55-4c0e-9d5b-0d6f4f2f7a11",
        ] {
            preferences.save_selection(text);
            assert_eq!(temp.open(None).selection(), Some(ONE));
            fs::write(temp.support().join("selection"), text).unwrap();
            assert_eq!(temp.open(None).selection(), None);
            fs::write(temp.support().join("selection"), ONE).unwrap();
        }
    }

    #[test]
    fn files_are_private_and_hold_only_layout() {
        let temp = Temp::new();
        let mut preferences = temp.open(None);
        preferences.save_layout(arranged());
        preferences.save_selection(ONE);
        assert_eq!(temp.names(), ["layout.json", "selection"]);
        let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(temp.support()), 0o700);
        for name in temp.names() {
            assert_eq!(mode(temp.support().join(name)), 0o600);
        }
        let bytes = fs::read(temp.support().join("layout.json")).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "fleetSplits",
                "sidebar",
                "version",
                "wide",
                "workspace",
                "workspaceSplit"
            ]
        );
    }

    #[test]
    fn links_are_neither_read_nor_written_through() {
        let temp = Temp::new();
        let target = temp.0.join("elsewhere");
        let original = r#"{"version":1,"wide":true}"#;
        fs::write(&target, original).unwrap();
        fs::create_dir(temp.support()).unwrap();
        symlink(&target, temp.support().join("layout.json")).unwrap();
        let mut preferences = temp.open(None);
        assert_eq!(preferences.layout(), Layout::default());
        preferences.save_layout(arranged());
        assert_eq!(fs::read_to_string(target).unwrap(), original);
        assert_eq!(temp.open(None).layout(), arranged());
    }

    #[test]
    fn unrelated_temporary_files_survive_a_collision() {
        let temp = Temp::new();
        fs::create_dir(temp.support()).unwrap();
        let other = temp
            .support()
            .join(format!(".layout.json.{}.0.tmp", std::process::id()));
        fs::write(&other, "untouched").unwrap();
        temp.open(None).save_layout(arranged());
        assert_eq!(fs::read_to_string(other).unwrap(), "untouched");
        assert_eq!(temp.open(None).layout(), arranged());
        assert_eq!(temp.names().len(), 2);
    }

    #[test]
    fn a_linked_support_folder_is_never_used() {
        let temp = Temp::new();
        let target = temp.0.join("other");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("selection"), ONE).unwrap();
        symlink(&target, temp.support()).unwrap();
        let mut p = temp.open(None);
        assert!(p.selection().is_none());
        p.save_selection(TWO);
        p.save_layout(arranged());
        assert_eq!(fs::read_to_string(target.join("selection")).unwrap(), ONE);
        assert!(!target.join("layout.json").exists());
    }

    #[test]
    fn an_unusable_location_keeps_preferences_in_memory() {
        let temp = Temp::new();
        // The adapter rejects these sockets. Do not mix them with the default broker.
        for socket in ["", "relative.sock"] {
            let mut preferences = temp.open(Some(socket));
            preferences.save_layout(arranged());
            preferences.save_selection(ONE);
            assert_eq!(preferences.layout(), arranged());
            assert_eq!(preferences.selection(), Some(ONE));
            assert!(!temp.support().exists());
        }
        // A file where the directory belongs makes every write fail.
        fs::write(temp.support(), "occupied").unwrap();
        let mut preferences = temp.open(None);
        preferences.save_layout(arranged());
        assert_eq!(preferences.layout(), arranged());
        assert_eq!(fs::read_to_string(temp.support()).unwrap(), "occupied");
        assert_eq!(Preferences::at(None, None).layout(), Layout::default());
    }
}
