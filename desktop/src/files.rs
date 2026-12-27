//! Local read-only inspector. Never run project programs or follow tree symlinks.
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    ffi::{CStr, CString, OsStr},
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path, PathBuf},
};

const ENTRIES: usize = 600;
const SCAN_LIMIT: usize = 10_000;
pub const MAX_DEPTH: usize = 24;
const BYTES: u64 = 512 * 1024;

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub dir: bool,
    pub depth: usize,
}

#[derive(Default)]
pub struct Tree {
    pub entries: Vec<Entry>,
    pub limited: bool,
    pub unavailable: usize,
}

fn valid_root(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| c == Component::ParentDir)
}

/// Lexical scope for navigation. The descriptor walk below enforces it at read time.
pub fn relative_path<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    let relative = path.strip_prefix(root).ok()?;
    (valid_root(root)
        && !relative.as_os_str().is_empty()
        && relative
            .components()
            .all(|c| matches!(c, Component::Normal(name) if !name.as_bytes().starts_with(b"."))))
    .then_some(relative)
}

fn mode_at(dir: &File, name: &CStr) -> io::Result<libc::mode_t> {
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: name is terminated, dir stays open and fstatat initializes stat on success.
    unsafe {
        if libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(stat.assume_init().st_mode & libc::S_IFMT)
    }
}

// Each lookup is a single component relative to an already opened directory.
// O_NOFOLLOW thus covers intermediates too, including a swapped expanded folder.
fn open_child(dir: &File, name: &OsStr, directory: bool) -> Result<File> {
    let name = CString::new(name.as_bytes())?;
    let mut flags =
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY;
    if directory {
        flags |= libc::O_DIRECTORY;
    } else {
        ensure!(
            mode_at(dir, &name)? == libc::S_IFREG,
            "Select a regular file. Links are skipped."
        );
    }
    // SAFETY: dir and name live across openat. No creation flags. The returned fd is ours.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: openat returned a new, valid descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(crate) fn open_directory(path: &Path) -> Result<File> {
    ensure!(
        valid_root(path),
        "Choose an absolute folder without parent traversal."
    );
    let mut dir = File::open("/")?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            dir = open_child(&dir, name, true)?;
        }
    }
    Ok(dir)
}

// Path-based read_dir would resolve a second time after the no-follow check.
struct Directory(*mut libc::DIR);

impl Drop for Directory {
    fn drop(&mut self) {
        // SAFETY: this stream is uniquely owned and came from fdopendir.
        unsafe { libc::closedir(self.0) };
    }
}

impl Directory {
    fn new(dir: &File) -> io::Result<Self> {
        let file = dir.try_clone()?;
        // SAFETY: fdopendir takes ownership of the duplicate only on success.
        let stream = unsafe { libc::fdopendir(file.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(file);
        Ok(Self(stream))
    }

    fn next(&mut self) -> io::Result<Option<(&CStr, u8)>> {
        // SAFETY: errno is thread-local. This stream has one reader. A returned
        // NUL-terminated d_name is borrowed only until the next mutable call.
        unsafe {
            #[cfg(target_os = "macos")]
            let errno = libc::__error();
            #[cfg(not(target_os = "macos"))]
            let errno = libc::__errno_location();
            *errno = 0;
            let entry = libc::readdir(self.0);
            if entry.is_null() {
                return if *errno == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::last_os_error())
                };
            }
            let name = &raw const (*entry).d_name;
            Ok(Some((CStr::from_ptr(name.cast()), (*entry).d_type)))
        }
    }
}

pub fn tree(root: &Path, expanded: &BTreeSet<PathBuf>) -> Result<Tree> {
    let dir =
        open_directory(root).context("Cannot open this folder. Check the path and avoid links.")?;
    let mut tree = Tree::default();
    walk(&dir, root, &mut tree, expanded, 0)?;
    Ok(tree)
}

fn walk(
    dir: &File,
    path: &Path,
    tree: &mut Tree,
    expanded: &BTreeSet<PathBuf>,
    depth: usize,
) -> io::Result<()> {
    let mut rows = vec![];
    let mut stream = Directory::new(dir)?;
    for index in 0..=SCAN_LIMIT {
        let Some((name, kind)) = stream.next()? else {
            break;
        };
        if index == SCAN_LIMIT {
            tree.limited = true;
            break;
        }
        if name.to_bytes().starts_with(b".") {
            continue;
        }
        let directory = match kind {
            libc::DT_DIR => true,
            libc::DT_REG => false,
            libc::DT_UNKNOWN => match mode_at(dir, name) {
                Ok(libc::S_IFDIR) => true,
                Ok(libc::S_IFREG) => false,
                Ok(_) => continue,
                Err(_) => {
                    tree.unavailable += 1;
                    continue;
                }
            },
            _ => continue,
        };
        let name = OsStr::from_bytes(name.to_bytes());
        rows.push(Entry {
            path: path.join(name),
            name: name.to_string_lossy().into_owned(),
            dir: directory,
            depth,
        });
    }
    drop(stream);
    rows.sort_by_cached_key(|r| (!r.dir, r.name.to_lowercase(), r.name.clone()));
    rows.truncate(ENTRIES + 1 - tree.entries.len());
    for row in rows {
        if tree.entries.len() >= ENTRIES {
            tree.limited = true;
            break;
        }
        let child = (row.dir && depth < MAX_DEPTH && expanded.contains(&row.path))
            .then(|| row.path.clone());
        tree.entries.push(row);
        if let Some(child) = child {
            let result = open_child(dir, child.file_name().unwrap(), true).and_then(|next| {
                walk(&next, &child, tree, expanded, depth + 1).map_err(Into::into)
            });
            if result.is_err() {
                tree.unavailable += 1;
            }
        }
    }
    Ok(())
}

pub fn load(root: &Path, path: &Path) -> Result<String> {
    ensure!(
        relative_path(root, path).is_some(),
        "Choose a visible file in this workspace."
    );
    let dir = open_directory(path.parent().unwrap())
        .context("Folder unavailable. Refresh files to check the path.")?;
    let file = open_child(&dir, path.file_name().unwrap(), false)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Select a regular file.");
    ensure!(metadata.len() <= BYTES, "Preview limit is 512 KiB.");
    let mut buf = vec![];
    file.take(BYTES + 1).read_to_end(&mut buf)?;
    ensure!(buf.len() as u64 <= BYTES, "Preview limit is 512 KiB.");
    ensure!(!buf.contains(&0), "Binary file. No text preview.");
    String::from_utf8(buf).context("Only UTF-8 text can be previewed.")
}

pub fn language(p: &Path) -> &'static str {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or_default();
    match ext.to_ascii_lowercase().as_str() {
        "rs" => "rust",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "py" => "python",
        "md" => "markdown",
        "toml" => "toml",
        "json" => "json",
        "css" => "css",
        "htm" | "html" => "html",
        "swift" => "swift",
        "yml" | "yaml" => "yaml",
        "go" => "go",
        "sh" | "bash" | "zsh" => "bash",
        "sql" => "sql",
        _ => "text",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::symlink,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            // The system temp path itself may be an alias (e.g. /var on macOS).
            let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "cd-inspector-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn preview_is_scoped() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        assert!(load(&root, &root.join("../Cargo.toml")).is_err());
        assert!(
            load(&root, &root.join("main.rs"))
                .unwrap()
                .contains("fn main")
        );
        assert!(
            tree(&root, &BTreeSet::new())
                .unwrap()
                .entries
                .iter()
                .any(|e| e.name == "main.rs")
        );
    }

    #[test]
    fn only_visible_descendants_are_preview_candidates() {
        let root = Path::new("/project");
        for bad in [
            "/project",
            "/project-old/a",
            "/project/../project/a",
            "/project/.env",
            "/project/src/.config/file",
            "src/a",
        ] {
            assert_eq!(relative_path(root, Path::new(bad)), None);
        }
        assert!(tree(Path::new("relative"), &BTreeSet::new()).is_err());
        assert_eq!(
            relative_path(root, Path::new("/project/src/a")),
            Some(Path::new("src/a"))
        );
        assert_eq!(language(Path::new("APP.TSX")), "typescript");
    }

    #[test]
    fn tree_sorts_folders_first_and_only_descends_when_expanded() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let src = root.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("main.rs"), "fn main() {}").unwrap();
        for name in ["z", ".hidden", "A"] {
            fs::write(root.join(name), "").unwrap();
        }
        let closed = tree(root, &BTreeSet::new()).unwrap();
        assert_eq!(closed.entries.len(), 3);
        let opened = tree(root, &BTreeSet::from([src.clone()])).unwrap();
        let rows: Vec<_> = opened
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.depth))
            .collect();
        assert_eq!(rows, [("src", 0), ("main.rs", 1), ("A", 0), ("z", 0)]);
        assert!(!opened.limited);
        assert_eq!(load(root, &src.join("main.rs")).unwrap(), "fn main() {}");
    }

    #[test]
    fn links_are_rejected_even_when_the_target_is_inside_or_the_root_is_a_link() {
        let fixture = Fixture::new();
        let root = fixture.0.join("root");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("file"), "text").unwrap();
        fs::write(fixture.0.join("outside"), "other").unwrap();
        symlink("src/file", root.join("inside")).unwrap();
        symlink("../outside", root.join("outside")).unwrap();
        symlink("src", root.join("alias")).unwrap();
        let alias = fixture.0.join("alias");
        symlink(&root, &alias).unwrap();

        let entries = tree(&root, &BTreeSet::from([root.join("alias")]))
            .unwrap()
            .entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, src);
        for name in ["inside", "outside", "alias/file", "src"] {
            assert!(load(&root, &root.join(name)).is_err(), "{name}");
        }
        for linked in [alias.clone(), alias.join("src")] {
            assert!(tree(&linked, &BTreeSet::new()).is_err());
            assert!(load(&linked, &linked.join("file")).is_err());
        }
        assert!(load(&alias, &alias.join("src/file")).is_err());
    }

    #[test]
    fn swapping_an_expanded_directory_cannot_redirect_listing_or_preview() {
        let fixture = Fixture::new();
        let root = fixture.0.join("root");
        let src = root.join("src");
        let other = fixture.0.join("other");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(src.join("file"), "original").unwrap();
        fs::write(other.join("file"), "other").unwrap();
        fs::write(other.join("extra"), "").unwrap();
        let expanded = BTreeSet::from([src.clone()]);
        let original = open_directory(&src).unwrap();
        let old_path = tree(&root, &expanded).unwrap().entries[1].path.clone();
        fs::rename(&src, root.join("moved")).unwrap();
        symlink(&other, &src).unwrap();

        let mut pinned = Tree::default();
        walk(&original, &src, &mut pinned, &expanded, 1).unwrap();
        assert_eq!(pinned.entries.len(), 1);
        assert!(load(&root, &old_path).is_err());
        let next = tree(&root, &expanded).unwrap();
        assert_eq!(next.entries.len(), 1);
        assert_eq!(next.entries[0].name, "moved");
    }

    #[test]
    fn preview_accepts_empty_and_exact_limit_but_rejects_binary_invalid_and_oversize() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let path = root.join("source");
        fs::write(&path, "").unwrap();
        assert_eq!(load(root, &path).unwrap(), "");
        fs::write(&path, vec![b'a'; BYTES as usize]).unwrap();
        assert_eq!(load(root, &path).unwrap().len(), BYTES as usize);
        for bytes in [vec![0], vec![0xff], vec![b'a'; BYTES as usize + 1]] {
            fs::write(&path, bytes).unwrap();
            assert!(load(root, &path).is_err());
        }
    }

    #[test]
    fn tree_reports_actual_truncation() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        for i in 0..ENTRIES {
            fs::write(root.join(format!("{i:04}")), "").unwrap();
        }
        assert!(!tree(root, &BTreeSet::new()).unwrap().limited);
        fs::write(root.join("extra"), "").unwrap();
        let capped = tree(root, &BTreeSet::new()).unwrap();
        assert_eq!(capped.entries.len(), ENTRIES);
        assert!(capped.limited);
    }
}
