use super::*;
use crate::tmux::{CockpitPreflight, Mode::*, host_window_id, tmux};

pub const FLEET_PANE_WINDOW_OPTION: &str = "@cyberdeck_fleet_pane";
pub const FLEET_PROCESS_WINDOW_OPTION: &str = "@cyberdeck_fleet_process";
const HOOKS: [&str; 2] = ["pane-exited", "after-kill-pane"];

async fn fingerprint(exec: &dyn Executor, pid: u64) -> Option<String> {
    if pid == 0 || pid > jsjson::MAX_SAFE_INTEGER {
        return None;
    }
    let output = exec
        .run(
            "ps",
            &[
                "-ww",
                "-p",
                &pid.to_string(),
                "-o",
                "lstart=",
                "-o",
                "command=",
            ],
            Capture,
        )
        .await;
    (output.success() && !output.stdout.trim_matches(crate::tmux::js_space).is_empty())
        .then(|| output.stdout.trim_matches(crate::tmux::js_space).to_owned())
}
fn quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_./:@%+-".contains(&c))
    {
        return s.into();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}
fn hook_command(node: &str, cli: &str, window: &str, path: Option<&str>) -> String {
    let mut command = format!(
        "{} {} nvim-layout rebalance -w {}",
        quote(node),
        quote(cli),
        quote(window)
    );
    if let Some(path) = path {
        command = format!("/usr/bin/env {} {command}", quote(&format!("PATH={path}")));
    }
    let escaped = command
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$");
    format!("run-shell -b \"{escaped}\"")
}
async fn clear(exec: &dyn Executor, window: &str, hooks: &[&str]) -> Vec<String> {
    let mut failures = vec![];
    for hook in hooks {
        if !tmux(exec, &["set-hook", "-u", "-w", "-t", window, hook], Ignore)
            .await
            .success()
        {
            failures.push(format!("{hook} hook"))
        }
    }
    for (name, label) in [
        (FLEET_PANE_WINDOW_OPTION, "Fleet pane option"),
        (FLEET_PROCESS_WINDOW_OPTION, "Fleet process option"),
    ] {
        if !tmux(
            exec,
            &["set-option", "-u", "-w", "-t", window, name],
            Ignore,
        )
        .await
        .success()
        {
            failures.push(label.into())
        }
    }
    failures
}

pub struct FleetNvimLayoutHooks<'a> {
    pub exec: &'a dyn Executor,
    pub node_path: &'a str,
    pub cli_path: &'a str,
    pub hook_path: Option<&'a str>,
    pub fleet_pid: u32,
}
impl FleetNvimLayoutHooks<'_> {
    async fn target(&self, check: &CockpitPreflight) -> Result<(String, String)> {
        let host = check.host_pane_id.as_ref().ok_or_else(|| {
            Error::new(
                "TMUX_PANE_UNKNOWN",
                "Fleet is not running in a tmux pane, so nvim layout cannot be enabled",
            )
        })?;
        Ok((host.clone(), host_window_id(self.exec, host).await?))
    }
    pub async fn install(&self, check: &CockpitPreflight, ids: &[String]) -> Result<()> {
        let (host, window) = self.target(check).await?;
        let proof = fingerprint(self.exec, self.fleet_pid.into())
            .await
            .ok_or_else(|| {
                Error::new(
                    "",
                    "Could not prove Fleet's process identity for nvim layout",
                )
            })?;
        let identity = jsjson::stringify(
            &json!({"pid":self.fleet_pid,"cliPath":self.cli_path,"fingerprint":proof}),
        )
        .map_err(std::io::Error::other)?;
        tmux(
            self.exec,
            &[
                "set-option",
                "-w",
                "-t",
                &window,
                FLEET_PANE_WINDOW_OPTION,
                &host,
            ],
            Ignore,
        )
        .await
        .require("record Fleet's pane for nvim layout")?;
        if !tmux(
            self.exec,
            &[
                "set-option",
                "-w",
                "-t",
                &window,
                FLEET_PROCESS_WINDOW_OPTION,
                &identity,
            ],
            Ignore,
        )
        .await
        .success()
        {
            tmux(
                self.exec,
                &[
                    "set-option",
                    "-u",
                    "-w",
                    "-t",
                    &window,
                    FLEET_PANE_WINDOW_OPTION,
                ],
                Ignore,
            )
            .await;
            return Err(Error::new(
                "",
                "tmux failed to record Fleet's process identity for nvim layout",
            ));
        }
        let command = hook_command(self.node_path, self.cli_path, &window, self.hook_path);
        for (i, name) in HOOKS.iter().enumerate() {
            if !tmux(
                self.exec,
                &["set-hook", "-w", "-t", &window, name, &command],
                Ignore,
            )
            .await
            .success()
            {
                clear(self.exec, &window, &HOOKS[..i]).await;
                return Err(Error::new(
                    "",
                    format!("tmux failed to install the nvim layout {name} hook"),
                ));
            }
        }
        if let Err(e) = rebalance_nvim_window(self.exec, &window, &host, ids, None).await {
            clear(self.exec, &window, &HOOKS).await;
            return Err(e);
        }
        Ok(())
    }
    pub async fn rebalance(
        &self,
        check: &CockpitPreflight,
        ids: &[String],
    ) -> Result<Option<WindowLayoutPlan>> {
        let (host, window) = self.target(check).await?;
        rebalance_nvim_window(self.exec, &window, &host, ids, None).await
    }
    pub async fn remove(&self, check: &CockpitPreflight) -> Result<()> {
        let (_, window) = self.target(check).await?;
        let failures = clear(self.exec, &window, &HOOKS).await;
        if !failures.is_empty() {
            return Err(Error::new(
                "",
                format!(
                    "tmux failed to clean up nvim layout: {}",
                    failures.join(", ")
                ),
            ));
        }
        Ok(())
    }
}

pub async fn rebalance_nvim_layout_from_hook(
    exec: &dyn Executor,
    window: &str,
    cli: &str,
) -> Option<WindowLayoutPlan> {
    let pane = tmux(
        exec,
        &[
            "show-options",
            "-w",
            "-v",
            "-t",
            window,
            FLEET_PANE_WINDOW_OPTION,
        ],
        Capture,
    )
    .await;
    if !pane.success() {
        return None;
    }
    let host = pane.stdout.trim_matches(crate::tmux::js_space);
    pane_index(host)?;
    let process = tmux(
        exec,
        &[
            "show-options",
            "-w",
            "-v",
            "-t",
            window,
            FLEET_PROCESS_WINDOW_OPTION,
        ],
        Capture,
    )
    .await;
    if !process.success() {
        return None;
    }
    let identity = jsjson::document(process.stdout.trim_matches(crate::tmux::js_space)).ok()?;
    if cli.is_empty() || identity["cliPath"] != cli {
        return None;
    }
    let pid = jsjson::js_number_to_index(&identity["pid"])?;
    let saved = identity["fingerprint"].as_str()?;
    if saved.is_empty() || fingerprint(exec, pid).await? != saved {
        return None;
    }
    rebalance_nvim_window(exec, window, host, &[], Some(cli))
        .await
        .ok()
        .flatten()
}
