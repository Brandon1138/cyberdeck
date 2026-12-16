use crate::{
    jsjson,
    tmux::{Error, Executor, Mode, Result},
};
use serde_json::{Value, json};
use std::{cmp::Ordering, collections::BinaryHeap};

pub const MAX_WORKTREE_CHANGES: usize = 500;
#[derive(Debug, PartialEq)]
pub struct WorktreeChange {
    pub path: String,
    pub line: u64,
    pub text: String,
}
#[derive(Debug)]
pub struct WorktreeChangeSet {
    pub changes: Vec<WorktreeChange>,
    pub dropped: usize,
    pub baseline: Value,
}
impl WorktreeChangeSet {
    fn push(&mut self, path: &str, line: u64, text: &str) {
        if self.changes.len() == MAX_WORKTREE_CHANGES {
            self.dropped += 1;
            return;
        }
        self.changes.push(WorktreeChange {
            path: path.into(),
            line,
            text: text.into(),
        })
    }
}
fn strip_prefix(path: &str) -> &str {
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
}
fn range(s: &str) -> Option<&str> {
    let digits = |v: &str| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit());
    let mut parts = s.split(',');
    let n = parts.next()?;
    (digits(n) && parts.next().is_none_or(digits) && parts.next().is_none()).then_some(n)
}
fn hunk(line: &str) -> Option<(u64, &str)> {
    let (old, remainder) = line.strip_prefix("@@ -")?.split_once(" +")?;
    range(old)?;
    let (new, context) = remainder.split_once(" @@")?;
    if context.contains(['\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    let n = range(new)?.parse::<u64>().ok()?.max(1);
    let context = context.trim_matches(crate::tmux::js_space);
    Some((
        n,
        if context.is_empty() {
            "changed"
        } else {
            context
        },
    ))
}
/// Emit borrowed slices so an enormous diff cannot allocate one String per discarded hunk.
pub fn parse_unified_diff(diff: &str, mut emit: impl FnMut(&str, u64, &str)) {
    let mut previous = None;
    let mut current = None;
    let mut has_hunks = false;
    for line in diff.split('\n').chain(std::iter::once("+++ /dev/null")) {
        if let Some(path) = line.strip_prefix("--- ") {
            previous = (path.trim_matches(crate::tmux::js_space) != "/dev/null")
                .then(|| strip_prefix(path.trim_matches(crate::tmux::js_space)));
        } else if let Some(path) = line.strip_prefix("+++ ") {
            if !has_hunks && let Some((file, deleted)) = current {
                emit(file, 1, if deleted { "deleted" } else { "changed" });
            }
            let deleted = path.trim_matches(crate::tmux::js_space) == "/dev/null";
            current = if deleted {
                previous
            } else {
                Some(strip_prefix(path.trim_matches(crate::tmux::js_space)))
            }
            .map(|p| (p, deleted));
            has_hunks = false;
        } else if let Some((file, deleted)) = current
            && let Some((n, text)) = hunk(line)
        {
            emit(file, n, if deleted { "deleted" } else { text });
            has_hunks = true;
        }
    }
}

// JS default Array.sort is lexicographic in UTF-16 code units.
#[derive(Eq, PartialEq)]
struct Name<'a>(&'a str);
impl Ord for Name<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        jsjson::utf16_units(self.0).cmp(jsjson::utf16_units(other.0))
    }
}
impl PartialOrd for Name<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
fn append_untracked(set: &mut WorktreeChangeSet, output: &str) {
    let remaining = MAX_WORKTREE_CHANGES - set.changes.len();
    let mut names = BinaryHeap::new();
    for path in output.split('\0').filter(|s| !s.is_empty()) {
        names.push(Name(path));
        if names.len() > remaining {
            names.pop();
            set.dropped += 1
        }
    }
    for Name(path) in names.into_sorted_vec() {
        set.push(path, 1, "untracked")
    }
}
async fn git(exec: &dyn Executor, cwd: &str, args: &[&str]) -> Result<String> {
    let mut argv = vec![
        "--no-optional-locks",
        "-c",
        "core.quotePath=false",
        "-C",
        cwd,
    ];
    argv.extend_from_slice(args);
    let output = exec.run("git", &argv, Mode::TrustedGit).await;
    if output.success() {
        return Ok(output.stdout);
    }
    Err(Error::new(
        "",
        output.error.unwrap_or_else(|| {
            format!("Command failed: git {}\n{}", argv.join(" "), output.stderr)
        }),
    ))
}

pub async fn diff_baseline(exec: &dyn Executor, cwd: &str) -> Value {
    let none = json!({"kind":"none","label":"no baseline"});
    let branch = git(
        exec,
        cwd,
        &["rev-parse", "--abbrev-ref", "refs/remotes/origin/HEAD"],
    )
    .await
    .unwrap_or_default();
    let branch = branch.trim_matches(crate::tmux::js_space);
    if branch.is_empty() {
        return none;
    }
    let merge = ["merge-base", branch, "HEAD"];
    let (fork, head) = tokio::join!(
        git(exec, cwd, &merge),
        git(exec, cwd, &["rev-parse", "HEAD"])
    );
    let (Ok(fork), Ok(head)) = (fork, head) else {
        return none;
    };
    let (fork, head) = (
        fork.trim_matches(crate::tmux::js_space),
        head.trim_matches(crate::tmux::js_space),
    );
    if fork.is_empty() || head.is_empty() {
        return none;
    }
    if fork == head {
        json!({"kind":"uncommitted","label":"uncommitted only","rev":head})
    } else {
        json!({"kind":"fork-point","label":format!("since {branch}"),"rev":fork})
    }
}

pub async fn worktree_changes(exec: &dyn Executor, cwd: &str) -> Result<WorktreeChangeSet> {
    let mut set = WorktreeChangeSet {
        changes: vec![],
        dropped: 0,
        baseline: json!({"kind":"not-a-repo","label":"not a git repository"}),
    };
    if !git(exec, cwd, &["rev-parse", "--is-inside-work-tree"])
        .await
        .is_ok_and(|s| s.trim_matches(crate::tmux::js_space) == "true")
    {
        return Ok(set);
    }
    set.baseline = diff_baseline(exec, cwd).await;
    let tracked = async {
        match set.baseline["rev"].as_str() {
            None => Ok(String::new()),
            Some(rev) => {
                git(
                    exec,
                    cwd,
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--unified=0",
                        rev,
                        "--",
                    ],
                )
                .await
            }
        }
    };
    let (diff, untracked) = tokio::try_join!(
        tracked,
        git(
            exec,
            cwd,
            &["ls-files", "--others", "--exclude-standard", "-z"]
        )
    )?;
    tokio::task::spawn_blocking(move || {
        parse_unified_diff(&diff, |p, n, t| set.push(p, n, t));
        append_untracked(&mut set, &untracked);
        set
    })
    .await
    .map_err(|e| Error::new("", e.to_string()))
}
