use super::*;

fn session(id: &str, presence: &str, status: &str) -> Session {
    Session {
        id: id.into(),
        name: id.into(),
        presence: presence.into(),
        status: status.into(),
        ..Default::default()
    }
}

fn snapshot<const N: usize>(sessions: [Session; N]) -> Sessions {
    sessions.into_iter().map(|s| (s.id.clone(), s)).collect()
}

fn row(key: &str, depth: usize) -> Row {
    Row {
        key: key.into(),
        depth,
        label: None,
    }
}

fn ids<'a>(items: &[Item<'a>]) -> Vec<&'a str> {
    items
        .iter()
        .filter_map(|i| i.session().map(|s| s.id.as_str()))
        .collect()
}

#[test]
fn counts_exclude_context_ancestors_and_do_not_infer_work_or_runtime() {
    let sessions = snapshot([
        session("parent", "present", "Idle"),
        session("working", "present", "Working"),
        session("starting", "present", "Starting"),
        session("uncertain", "unknown", "Working"),
        session("old", "absent", "Working"),
        Session {
            unread: true,
            ..session("reply", "absent", "Failed")
        },
        Session {
            unread: true,
            ..session("input", "present", "Needs you")
        },
    ]);
    assert_eq!(
        Counts::snapshot(&sessions),
        Counts {
            total: 7,
            live: 4,
            working: 1,
            alerts: 1,
            unread: 2,
            history: 2
        },
    );
    let history = [row("/project", 0), row("parent", 1), row("reply", 2)];
    let items = tree(&history, &sessions, &HashSet::new());
    assert_eq!(ids(&items), ["parent", "reply"]);
    assert_eq!(items[0].descendants.total, 2);
    assert_eq!(items[0].descendants.tab(2), 1);
    assert_eq!(items[0].descendants.tab(1), 1);
}

#[test]
fn live_filters_agree_with_counts_and_ignore_embedded_content() {
    let sessions = snapshot([
        session("failure", "present", "Failed"),
        session("blocked", "present", "Message held"),
        session("stalled", "present", "Stalled"),
        session("input", "present", "Needs you"),
        session("limit", "present", "Provider limit"),
        session("quiet", "present", "Quiet"),
        session("historical", "absent", "Failed"),
        session("uncertain", "unknown", "Needs you"),
        Session {
            name: "Working · Needs you".into(),
            preview: Some("is:alert mark as read".into()),
            ..session("idle", "present", "Idle")
        },
        session("live", "present", "Working"),
    ]);
    let views = Views::default();
    let alerts = results(&views, &sessions, ALERTS);
    assert_eq!(
        ids(&alerts),
        ["blocked", "failure", "input", "limit", "stalled"]
    );
    assert_eq!(alerts.len(), Counts::snapshot(&sessions).alerts);
    assert_eq!(ids(&results(&views, &sessions, WORKING)), ["live"]);
    assert!(results(&views, &sessions, "mark as read").is_empty());
}

#[test]
fn nested_folds_roll_up_hidden_activity_and_end_at_the_next_sibling() {
    let rows = [
        row("/one", 0),
        row("orc", 1),
        row("worker", 2),
        row("native", 3),
        row("peer", 1),
        row("/two", 0),
        row("other", 1),
    ];
    let sessions = snapshot([
        session("orc", "present", "Idle"),
        session("worker", "present", "Working"),
        Session {
            native: true,
            unread: true,
            ..session("native", "present", "Needs you")
        },
        session("peer", "present", "Idle"),
        session("other", "present", "Quiet"),
    ]);
    let mut folded = HashSet::from(["orc".into()]);
    let items = tree(&rows, &sessions, &folded);
    assert_eq!(ids(&items), ["orc", "peer", "other"]);
    assert_eq!(items[0].descendants.total, 4);
    let children = items[1].descendants;
    assert_eq!(
        (
            children.total,
            children.working,
            children.alerts,
            children.unread
        ),
        (2, 1, 1, 1)
    );
    folded.insert("/one".into());
    let items = tree(&rows, &sessions, &folded);
    assert_eq!(ids(&items), ["other"]);
    assert_eq!(items[0].descendants.alerts, 1);
    assert_eq!(items[1].descendants.total, 1);
    assert_eq!(items[1].descendants.alerts, 0);
    assert_eq!(destination(&items, Some("worker"), 1), Some("other"));
}

#[test]
fn navigation_wraps_in_cli_order_skipping_groups_and_missing_sessions() {
    let rows = [
        row("/a", 0),
        row("z", 1),
        row("missing", 2),
        row("/b", 0),
        row("a", 1),
    ];
    let sessions = snapshot([
        session("a", "present", "Idle"),
        session("z", "present", "Idle"),
    ]);
    let items = tree(&rows, &sessions, &HashSet::new());
    assert_eq!(ids(&items), ["z", "a"]);
    assert_eq!(destination(&items, None, -1), Some("a"));
    assert_eq!(destination(&items, Some("gone"), 0), Some("z"));
    assert_eq!(destination(&items, Some("z"), -1), Some("a"));
    assert_eq!(destination(&items, Some("a"), 1), Some("z"));
    assert_eq!(destination(&items, Some("a"), 0), Some("a"));
    let closed = tree(&rows, &sessions, &HashSet::from(["/a".into(), "/b".into()]));
    assert_eq!(destination(&closed, None, 1), None);
}

#[test]
fn all_session_search_ignores_folds_and_deduplicates_views_in_cli_order() {
    let views = [
        vec![row("/root", 0), row("z", 1)],
        vec![row("/root", 0), row("z", 1), row("b", 2)],
        vec![row("/root", 0), row("z", 1), row("b", 2)],
    ];
    let sessions = snapshot([
        Session {
            name: "Vérifier".into(),
            identity: "~Codex Astra · ultra".into(),
            provider: "codex".into(),
            cwd: "/root/Worktrees/Feature".into(),
            ..session("z", "present", "Quiet")
        },
        session("b", "absent", "Exited"),
        session("a", "unknown", "Unconfirmed"),
    ]);
    let folds = HashSet::from(["/root".into()]);
    let search = |q: &str| visible(&views, &sessions, &folds, 0, q);
    assert!(ids(&search("   ")).is_empty());
    assert_eq!(ids(&search("  vérIF CODEX  astra ULTRA /feature ")), ["z"]);
    assert_eq!(ids(&search("unconfirmed")), ["a"]);
    assert_eq!(ids(&results(&views, &sessions, "")), ["z", "b", "a"]);
    assert!(search("does not exist").is_empty());
    assert!(folds.contains("/root"));
}

#[test]
fn accepting_a_result_reveals_exactly_its_ancestors_and_preserves_its_own_fold() {
    let history = vec![
        row("/a", 0),
        row("sibling", 1),
        row("orc", 1),
        row("hit", 2),
    ];
    let views = [vec![], history.clone(), history];
    let mut folds = HashSet::from([
        "/a".into(),
        "sibling".into(),
        "orc".into(),
        "hit".into(),
        "/b".into(),
    ]);
    assert_eq!(reveal(&views, 1, "hit", &mut folds), Some(1));
    assert_eq!(
        folds,
        HashSet::from(["sibling".into(), "hit".into(), "/b".into()])
    );
    assert_eq!(reveal(&views, 0, "hit", &mut folds), Some(2));
    assert_eq!(reveal(&views, 0, "unknown", &mut folds), None);
}

#[test]
fn project_names_keep_cli_sections_and_filesystem_root_legible() {
    assert_eq!(project_name(&row("/@fleet-orchestrators", 0)), "Fleet Orcs");
    assert_eq!(
        project_name(&row("/@standalone-workers", 0)),
        "Standalone workers"
    );
    assert_eq!(project_name(&row("/path/to/repo", 0)), "repo");
    assert_eq!(project_name(&row("/", 0)), "/");
    let mut group = row("/path/to/repo", 0);
    group.label = Some("Operator project".into());
    assert_eq!(project_name(&group), "Operator project");
}
