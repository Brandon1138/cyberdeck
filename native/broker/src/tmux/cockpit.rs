use super::{Error, Executor, Mode::*, Output, Result, pane_index, resolve, tmux};
use sha2::{Digest, Sha256};
use std::path::Path;

pub struct CockpitPreflight {
    pub tmux_version: String,
    pub inside_tmux: bool,
    pub host_pane_id: Option<String>,
}
impl CockpitPreflight {
    pub fn presentation_command(&self) -> &'static str {
        if self.inside_tmux {
            "switch-client"
        } else {
            "attach-session"
        }
    }
}
fn location_error(what: &str, result: &Output) -> Error {
    let detail = result.stderr.trim_matches(crate::tmux::js_space);
    let suffix = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    Error::new(
        "",
        format!("tmux failed to locate the {what} Fleet is running in{suffix}"),
    )
}
pub async fn host_window_id(exec: &dyn Executor, pane: &str) -> Result<String> {
    let result = tmux(
        exec,
        &["display-message", "-p", "-t", pane, "#{window_id}"],
        Capture,
    )
    .await;
    if !result.success() || result.stdout.trim_matches(crate::tmux::js_space).is_empty() {
        return Err(location_error("window", &result));
    }
    Ok(result.stdout.trim_matches(crate::tmux::js_space).into())
}
pub async fn preflight_cockpit(
    exec: &dyn Executor,
    inside: Option<bool>,
    host: Option<&str>,
) -> Result<CockpitPreflight> {
    let version = tmux(exec, &["-V"], Capture).await;
    if !version.success() {
        return Err(Error::new(
            "TMUX_NOT_AVAILABLE",
            "Native tmux is required for `cyberdeck cockpit`; install tmux and retry",
        ));
    }
    let inside_tmux =
        inside.unwrap_or_else(|| std::env::var_os("TMUX").is_some_and(|s| !s.is_empty()));
    let mut pane = None;
    if inside_tmux {
        pane = host.map(str::to_owned);
        if pane.is_none() && inside.is_none() {
            pane = std::env::var("TMUX_PANE")
                .ok()
                .filter(|s| pane_index(s).is_some())
                .map(|s| s.trim_matches(crate::tmux::js_space).into());
        }
        if pane.is_none() {
            let result = tmux(exec, &["display-message", "-p", "#{pane_id}"], Capture).await;
            if !result.success() {
                return Err(location_error("pane", &result));
            }
            pane = pane_index(&result.stdout)
                .map(|_| result.stdout.trim_matches(crate::tmux::js_space).to_owned());
        }
        if let Some(id) = &pane {
            host_window_id(exec, id).await?;
        }
    }
    Ok(CockpitPreflight {
        tmux_version: version.stdout.trim_matches(crate::tmux::js_space).into(),
        inside_tmux,
        host_pane_id: pane,
    })
}
pub fn cockpit_session_name(cwd: &str) -> Result<String> {
    let full = resolve(Path::new(cwd))?;
    let hash = Sha256::digest(crate::jsjson::node_utf8(&full).as_bytes());
    Ok(format!("cyberdeck-{}", hex::encode(&hash[..5])))
}
/// Fields are separated by spaces: tmux prints a tab as `_` outside a UTF-8 locale.
pub fn find_live_orchestrator_pane<'a>(output: &'a str, session_id: &str) -> Option<&'a str> {
    output.split('\n').find_map(|line| {
        let mut parts = line.splitn(3, ' ');
        let id = parts.next()?;
        (parts.next()?.trim_matches(crate::tmux::js_space) == "0"
            && parts.next().unwrap_or_default().contains(session_id))
        .then_some(id)
    })
}
pub struct Cockpit<'a> {
    pub node_path: &'a str,
    pub cli_path: &'a str,
    pub cwd: &'a str,
    pub orchestrator_session_id: &'a str,
}

async fn focus(exec: &dyn Executor, id: &str) -> Result<()> {
    tmux(exec, &["select-pane", "-t", id], Ignore)
        .await
        .require("focus orchestrator attachment pane")?;
    Ok(())
}
pub async fn launch_cockpit(
    exec: &dyn Executor,
    options: Cockpit<'_>,
    preflight: Option<CockpitPreflight>,
) -> Result<()> {
    let cli = resolve(Path::new(options.cli_path))?;
    let node = options.node_path;
    let id = options.orchestrator_session_id;
    let check = match preflight {
        Some(p) => p,
        None => preflight_cockpit(exec, None, None).await?,
    };
    if let Some(host) = &check.host_pane_id {
        let window = host_window_id(exec, host).await?;
        let panes = tmux(
            exec,
            &[
                "list-panes",
                "-t",
                &window,
                "-F",
                "#{pane_id} #{pane_dead} #{pane_start_command}",
            ],
            Capture,
        )
        .await
        .require("inspect the tmux window Fleet is running in")?;
        if let Some(existing) = find_live_orchestrator_pane(&panes, id) {
            return focus(exec, existing).await;
        }
        tmux(
            exec,
            &["split-window", "-h", "-t", host, node, &cli, "attach", id],
            Ignore,
        )
        .await
        .require("create orchestrator attachment pane")?;
        return Ok(());
    }
    let name = cockpit_session_name(options.cwd)?;
    let created = !tmux(exec, &["has-session", "-t", &name], Ignore)
        .await
        .success();
    if created {
        tmux(
            exec,
            &["new-session", "-d", "-s", &name, node, &cli, "dashboard"],
            Ignore,
        )
        .await
        .require("create cyberdeck tmux session")?;
        tmux(exec, &["set-option", "-s", "escape-time", "10"], Ignore).await;
    }
    let presentation: Result<()> = async {
        let existing = if created {
            None
        } else {
            let panes = tmux(
                exec,
                &[
                    "list-panes",
                    "-t",
                    &name,
                    "-F",
                    "#{pane_id} #{pane_start_command}",
                ],
                Capture,
            )
            .await
            .require("inspect cyberdeck tmux panes")?;
            panes
                .split('\n')
                .filter_map(|line| line.split_once(' '))
                .find(|(_, cmd)| cmd.contains(id))
                .map(|(pane, _)| pane.to_owned())
        };
        if let Some(existing) = existing {
            focus(exec, &existing).await?;
        } else {
            let mode = if check.inside_tmux {
                "switch"
            } else {
                "detach"
            };
            tmux(
                exec,
                &[
                    "split-window",
                    "-h",
                    "-t",
                    &name,
                    node,
                    &cli,
                    "attach",
                    id,
                    "--cockpit-return",
                    mode,
                ],
                Ignore,
            )
            .await
            .require("create orchestrator attachment pane")?;
        }
        let action = if check.inside_tmux {
            "switch to"
        } else {
            "attach"
        };
        tmux(exec, &[check.presentation_command(), "-t", &name], Inherit)
            .await
            .require(&format!("{action} cyberdeck tmux session"))?;
        Ok(())
    }
    .await;
    if let Err(mut e) = presentation {
        if created
            && !tmux(exec, &["kill-session", "-t", &name], Ignore)
                .await
                .success()
        {
            e.message.push_str(
                "; cleanup also failed: tmux failed to remove the newly created cockpit session",
            );
        }
        return Err(e);
    }
    Ok(())
}

pub async fn detach_cockpit(exec: &dyn Executor, detach: bool) {
    if detach || !tmux(exec, &["switch-client", "-l"], Ignore).await.success() {
        tmux(exec, &["detach-client"], Ignore).await;
    }
}
#[derive(Debug, PartialEq)]
pub struct CockpitPane {
    pub pane_id: String,
    pub index: f64,
    pub command: String,
}
pub async fn inspect_cockpit_panes(exec: &dyn Executor) -> Vec<CockpitPane> {
    let result = tmux(
        exec,
        &[
            "list-panes",
            "-t",
            "cyberdeck",
            "-F",
            "#{pane_id} #{pane_index} #{pane_current_command}",
        ],
        Capture,
    )
    .await;
    if !result.success() {
        return vec![];
    }
    result
        .stdout
        .split('\n')
        .filter_map(|line| {
            let mut parts = line.trim_matches(crate::tmux::js_space).splitn(3, ' ');
            let pane_id = parts.next()?.into();
            let raw = parts.next()?;
            let index = if raw.is_empty() {
                0.0
            } else {
                raw.parse().unwrap_or(f64::NAN)
            };
            Some(CockpitPane {
                pane_id,
                index,
                command: parts.next().unwrap_or_default().into(),
            })
        })
        .collect()
}
