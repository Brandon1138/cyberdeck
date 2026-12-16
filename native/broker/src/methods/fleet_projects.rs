//! Fleet registers a repository only after accepting the parent of a linked worktree.
//! A literal registration can be removed even when the checkout has disappeared.
use super::RequestParams;
use crate::{
    protocol::{MethodResult, RpcError},
    server::{MethodRegistry, writers},
    store::{FleetPreferenceStore, StoreError, jobs::schema},
    tmux::{self, Executor, Mode},
};
use parking_lot::Mutex;
use serde_json::{Value, json, value::RawValue};
use std::{path::Path, sync::Arc};

const ADD: &str = "fleet.project.add";
const REMOVE: &str = "fleet.project.remove";

pub(super) fn register(registry: &mut MethodRegistry, root: &Path) {
    let store = Arc::new(Mutex::new(FleetPreferenceStore::new(root)));
    for method in [ADD, REMOVE] {
        let clients = registry.fleet_clients.clone();
        let store = store.clone();
        registry.register(method, move |_, raw: Box<RawValue>| {
            let store = store.clone();
            let clients = clients.clone();
            async move {
                let input = raw.decode()?;
                let params =
                    schema::params(method, &input).map_err(|issues| super::invalid(&issues))?;
                let result = execute(&tmux::SystemExecutor, store, method, &params).await?;
                clients.invalidate();
                Ok(result)
            }
        });
    }
}
fn error(e: StoreError) -> RpcError {
    RpcError::new(e.code(), e.to_string())
}
fn resolve(path: &Path) -> Result<String, RpcError> {
    tmux::resolve(path).map_err(|e| RpcError::new("INTERNAL_ERROR", e.message))
}

async fn git(exec: &dyn Executor, cwd: &str, arg: &str) -> String {
    let output = exec
        .run(
            "git",
            &[
                "--no-optional-locks",
                "-c",
                "core.quotePath=false",
                "-C",
                cwd,
                "rev-parse",
                arg,
            ],
            Mode::TrustedGit,
        )
        .await;
    if output.success() {
        output.stdout.trim_matches(tmux::js_space).to_owned()
    } else {
        String::new()
    }
}
async fn project(
    exec: &dyn Executor,
    cwd: &str,
) -> Result<Option<(String, String, bool)>, RpcError> {
    let top = git(exec, cwd, "--show-toplevel").await;
    if top.is_empty() {
        return Ok(None);
    }
    let (dir, common) = tokio::join!(
        git(exec, cwd, "--git-dir"),
        git(exec, cwd, "--git-common-dir")
    );
    if !dir.is_empty() && !common.is_empty() {
        let common = resolve(&Path::new(cwd).join(common))?;
        let path = Path::new(&common);
        if path.file_name().is_some_and(|s| s == ".git")
            && resolve(&Path::new(cwd).join(dir))? != common
            && let Some(parent) = path.parent()
        {
            return Ok(Some((parent.to_string_lossy().into_owned(), top, true)));
        }
    }
    Ok(Some((top.clone(), top, false)))
}
async fn change(
    store: Arc<Mutex<FleetPreferenceStore>>,
    root: String,
    registered: bool,
) -> Result<bool, RpcError> {
    writers::spawn(move || {
        let mut store = store.lock();
        let prior = store
            .select(|p| p.projects.get(&root) == Some(&true))
            .map_err(error)?;
        if prior != registered {
            store.set_project(&root, registered).map_err(error)?;
        }
        Ok(prior)
    })
    .await
    .map_err(|e| RpcError::new("INTERNAL_ERROR", e.to_string()))?
}
async fn execute(
    exec: &dyn Executor,
    store: Arc<Mutex<FleetPreferenceStore>>,
    method: &str,
    p: &Value,
) -> MethodResult {
    let literal = resolve(Path::new(p["path"].as_str().expect("validated path")))?;
    if method == REMOVE && change(store.clone(), literal.clone(), false).await? {
        return Ok(json!({"removed":true,"root":literal}));
    }
    let resolution = project(exec, &literal).await?;
    if method == REMOVE {
        let root = resolution.map_or(literal, |r| r.0);
        let removed = change(store, root.clone(), false).await?;
        return Ok(json!({"removed":removed,"root":root}));
    }
    let (root, top, linked) = resolution.ok_or_else(|| {
        RpcError::new(
            "INVALID_REQUEST",
            format!("Not a Git repository: {literal}"),
        )
    })?;
    if linked && p["acceptParent"] != true {
        return Ok(json!({"status":"worktree","root":root,"toplevel":top}));
    }
    let prior = change(store, root.clone(), true).await?;
    Ok(json!({"status":"registered","root":root,"toplevel":top,"alreadyRegistered":prior}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{jsjson, methods::control::wave_tests::*};

    struct Git;
    impl Executor for Git {
        fn run<'a>(
            &'a self,
            command: &'a str,
            args: &'a [&'a str],
            mode: Mode,
        ) -> futures::future::BoxFuture<'a, tmux::Output> {
            assert_eq!(command, "git");
            assert!(matches!(mode, Mode::TrustedGit));
            let cwd = args[4];
            let stdout = match args[6] {
                "--show-toplevel" => format!("{cwd}\n"),
                "--git-dir" if cwd == "/linked" => "/repo/.git/worktrees/linked".into(),
                "--git-common-dir" | "--git-dir" => "/repo/.git".into(),
                _ => panic!(),
            };
            Box::pin(async move {
                tmux::Output {
                    status: Some(i32::from(cwd == "/bad")),
                    stdout,
                    stderr: String::new(),
                    error: None,
                }
            })
        }
    }

    #[tokio::test]
    async fn project_wire_and_durable_dispositions() {
        let tmp = tempfile::tempdir().unwrap();
        let mut f = seed(
            tmp.path(),
            include_str!("../../tests/oracles/rt-jobs/fleet.json"),
        );
        let store = Arc::new(Mutex::new(FleetPreferenceStore::new(tmp.path())));
        for c in f["calls"].as_array().unwrap() {
            let method = c["method"].as_str().unwrap();
            let result = match schema::params(method, &c["params"]) {
                Ok(p) => execute(&Git, store.clone(), method, &p).await,
                Err(issues) => Err(crate::methods::invalid(&issues)),
            };
            check(c, result);
        }
        // FleetPreferenceStore owns these two non-injectable fields. Substitute
        // only their validated values into the oracle's otherwise opaque bytes.
        let actual =
            std::fs::read_to_string(tmp.path().join("ui/fleet-preferences.jsonl")).unwrap();
        let mut expected = f["after"][1]["body"].as_str().unwrap().to_owned();
        for (i, line) in actual.lines().enumerate() {
            let row = jsjson::parse(line).unwrap();
            let id = row["eventId"].as_str().unwrap();
            let time = row["persistedAt"].as_str().unwrap();
            assert!(schema::uuid(id) && schema::datetime(time));
            let prior = jsjson::parse(expected.lines().nth(i).unwrap()).unwrap();
            expected = expected
                .replacen(prior["eventId"].as_str().unwrap(), id, 1)
                .replacen("2026-12-15T00:00:00.123Z", time, 1);
        }
        f["after"][1]["body"] = expected.into();
        check_tree(tmp.path(), &f);
    }
}
