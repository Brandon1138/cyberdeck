//! A presentation of the adapter snapshot. Only CLI rows establish ownership.
//! A session may be context in another view, or have no row in any view.
use super::{BTreeMap, HashSet, Row, Session, basename};
use std::path::Path;

mod panel;
pub(super) use panel::rail;
#[cfg(test)]
mod tests;

type Sessions = BTreeMap<String, Session>;
type Views = [Vec<Row>; 3];

#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Counts {
    total: usize,
    live: usize,
    unread: usize,
    history: usize,
    working: usize,
    alerts: usize,
}

fn working(s: &Session) -> bool {
    s.presence == "present" && s.status == "Working"
}

fn alert(s: &Session) -> bool {
    s.presence == "present"
        && matches!(
            s.status.as_str(),
            "Needs you" | "Message held" | "Stalled" | "Provider limit" | "Failed"
        )
}

impl Counts {
    fn add(&mut self, s: &Session) {
        self.total += 1;
        self.live += usize::from(s.presence == "present");
        self.unread += usize::from(s.unread);
        self.history += usize::from(s.presence == "absent");
        self.working += usize::from(working(s));
        self.alerts += usize::from(alert(s));
    }

    fn snapshot(sessions: &Sessions) -> Self {
        let mut counts = Self::default();
        for s in sessions.values() {
            counts.add(s);
        }
        counts
    }

    fn tab(self, tab: usize) -> usize {
        [self.live, self.unread, self.history][tab]
    }

    fn alerts_label(self) -> String {
        let label = if self.alerts == 1 { "alert" } else { "alerts" };
        format!("{} {label}", self.alerts)
    }
}

pub(super) struct Item<'a> {
    depth: usize,
    target: Target<'a>,
    folded: bool,
    descendants: Counts,
}

enum Target<'a> {
    Group(&'a Row),
    Session(&'a Session),
}

impl<'a> Item<'a> {
    fn session(&self) -> Option<&'a Session> {
        match self.target {
            Target::Session(s) => Some(s),
            Target::Group(_) => None,
        }
    }
}

fn project_name(row: &Row) -> String {
    match row.key.as_str() {
        "/@fleet-orchestrators" => "Fleet Orcs".into(),
        "/@standalone-workers" => "Standalone workers".into(),
        _ => row
            .label
            .as_ref()
            .filter(|s| !s.is_empty() && !s.starts_with('/'))
            .cloned()
            .unwrap_or_else(|| short_path(&row.key)),
    }
}

fn short_path(path: &str) -> String {
    let tail = basename(Path::new(path));
    if tail.is_empty() {
        path.to_owned()
    } else {
        tail
    }
}

// Keep only visible ancestors on the stack. A hidden worker still contributes
// to every visible ancestor's summary, but never becomes a navigation target.
fn tree<'a>(rows: &'a [Row], sessions: &'a Sessions, folded: &HashSet<String>) -> Vec<Item<'a>> {
    let mut items: Vec<Item> = Vec::new();
    let mut parents: Vec<usize> = Vec::new();
    for row in rows {
        while parents.last().is_some_and(|&i| items[i].depth >= row.depth) {
            parents.pop();
        }
        let target = if row.depth == 0 {
            Target::Group(row)
        } else {
            let Some(s) = sessions.get(&row.key) else {
                continue;
            };
            for &i in &parents {
                items[i].descendants.add(s);
            }
            if parents.last().is_some_and(|&i| items[i].folded) {
                continue;
            }
            Target::Session(s)
        };
        parents.push(items.len());
        items.push(Item {
            depth: row.depth,
            target,
            folded: folded.contains(&row.key),
            descendants: Counts::default(),
        });
    }
    items.retain(|item| item.depth > 0 || item.descendants.total > 0);
    items
}

const ALERTS: &str = "is:alert";
const WORKING: &str = "is:working";

fn matches(s: &Session, terms: &[&str]) -> bool {
    let mut text = None;
    terms.iter().all(|term| match *term {
        ALERTS => alert(s),
        WORKING => working(s),
        _ => text
            .get_or_insert_with(|| {
                format!(
                    "{}\n{}\n{}\n{}\n{}\n{}",
                    s.name, s.provider, s.identity, s.cwd, s.status, s.id
                )
                .to_lowercase()
            })
            .contains(*term),
    })
}

// Results are flat and explicitly scoped to all sessions. Preserve CLI order,
// deduplicate structural ancestors, then include unlisted records (e.g. unknown
// presence). A result is never made a child of a coincidental path match.
fn results<'a>(views: &Views, sessions: &'a Sessions, query: &str) -> Vec<Item<'a>> {
    let lower = query.to_lowercase();
    let terms = lower.split_whitespace().collect::<Vec<_>>();
    let mut seen = HashSet::new();
    [&views[0], &views[2], &views[1]]
        .into_iter()
        .flatten()
        .filter(|r| r.depth > 0)
        .filter_map(|r| sessions.get(&r.key))
        .chain(sessions.values())
        .filter(|s| seen.insert(&s.id) && matches(s, &terms))
        .map(|s| Item {
            depth: 1,
            target: Target::Session(s),
            folded: false,
            descendants: Counts::default(),
        })
        .collect()
}

pub(super) fn visible<'a>(
    views: &'a Views,
    sessions: &'a Sessions,
    folded: &HashSet<String>,
    tab: usize,
    query: &str,
) -> Vec<Item<'a>> {
    if query.trim().is_empty() {
        tree(&views[tab], sessions, folded)
    } else {
        results(views, sessions, query)
    }
}

pub(super) fn destination<'a>(
    items: &[Item<'a>],
    current: Option<&str>,
    delta: isize,
) -> Option<&'a str> {
    let ids: Vec<_> = items
        .iter()
        .filter_map(|i| i.session().map(|s| s.id.as_str()))
        .collect();
    if ids.is_empty() {
        return None;
    }
    let index = match ids.iter().position(|&id| Some(id) == current) {
        Some(i) => (i as isize + delta).rem_euclid(ids.len() as isize) as usize,
        None if delta < 0 => ids.len() - 1,
        None => 0,
    };
    Some(ids[index])
}

/// Explicitly opening a search hit reveals just that branch. Prefer the
/// current tab. Unknown runtimes can be searchable without having a tab.
pub(super) fn reveal(
    views: &Views,
    tab: usize,
    id: &str,
    folded: &mut HashSet<String>,
) -> Option<usize> {
    for index in [tab, 0, 2, 1] {
        let rows = &views[index];
        if let Some(pos) = rows.iter().position(|r| r.depth > 0 && r.key == id) {
            let mut depth = rows[pos].depth;
            for ancestor in rows[..pos].iter().rev() {
                if ancestor.depth < depth {
                    folded.remove(&ancestor.key);
                    depth = ancestor.depth;
                    if depth == 0 {
                        break;
                    }
                }
            }
            return Some(index);
        }
    }
    None
}
