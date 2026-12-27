//! Local read-only inspector. Never run project programs or follow tree symlinks.
use anyhow::{Result, ensure};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};
const ENTRIES: usize = 600;
const BYTES: u64 = 512 * 1024;
#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub dir: bool,
    pub depth: usize,
}

pub fn tree(root: &Path, expanded: &BTreeSet<PathBuf>) -> Result<Vec<Entry>> {
    ensure!(root.is_absolute(), "Choose an absolute workspace path.");
    let mut entries = vec![];
    walk(root, &mut entries, expanded, 0)?;
    Ok(entries)
}
fn walk(
    dir: &Path,
    out: &mut Vec<Entry>,
    expanded: &BTreeSet<PathBuf>,
    depth: usize,
) -> io::Result<()> {
    let mut rows = vec![];
    for file in fs::read_dir(dir)?.take(10000) {
        let file = file?;
        let name = file.file_name().to_string_lossy().to_string();
        let kind = file.file_type()?;
        if name.starts_with('.') || !(kind.is_dir() || kind.is_file()) {
            continue;
        }
        rows.push(Entry {
            path: file.path(),
            name,
            dir: kind.is_dir(),
            depth,
        });
    }
    rows.sort_by_cached_key(|r| (!r.dir, r.name.to_lowercase()));
    for row in rows {
        if out.len() >= ENTRIES {
            break;
        }
        let recurse = row.dir && expanded.contains(&row.path) && depth < 24;
        let path = row.path.clone();
        out.push(row);
        if recurse {
            walk(&path, out, expanded, depth + 1)?;
        }
    }
    Ok(())
}

pub fn load(root: &Path, path: &Path) -> Result<String> {
    use std::os::unix::fs::OpenOptionsExt;
    let root = root.canonicalize()?;
    let actual = path.canonicalize()?;
    ensure!(actual.starts_with(&root), "File is outside this workspace.");
    #[cfg(target_os = "macos")]
    let flags = libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK;
    #[cfg(not(target_os = "macos"))]
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(actual)?;
    ensure!(file.metadata()?.is_file(), "Select a regular file.");
    let mut buf = vec![];
    file.take(BYTES + 1).read_to_end(&mut buf)?;
    ensure!(buf.len() as u64 <= BYTES, "Preview limit is 512 KiB.");
    ensure!(!buf.contains(&0), "Binary file · No text preview");
    Ok(String::from_utf8(buf)?)
}
pub fn language(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()).unwrap_or_default() {
        "rs" => "rust",
        "ts" | "tsx" => "typescript",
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
        "sh" | "zsh" => "bash",
        "sql" => "sql",
        _ => "text",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
                .iter()
                .any(|e| e.name == "main.rs")
        );
    }
}
