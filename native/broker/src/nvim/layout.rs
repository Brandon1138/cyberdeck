use super::*;
use crate::tmux::{Mode::*, find_live_orchestrator_pane, tmux};

pub const NVIM_LAYOUT_WINDOW_FORMAT: &str =
    "#{window_width}\t#{window_height}\t#{window_zoomed_flag}";
pub const MINIMUM_LAYOUT_USABLE_COLUMNS: i64 = 120;
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Role {
    Fleet,
    Orc,
    Nvim,
}
#[derive(Debug)]
pub struct LayoutPane {
    pub pane_id: String,
    pub dead: bool,
    pub left: i64,
    pub top: i64,
    pub height: i64,
    pub width: i64,
    pub current_command: String,
    pub start_command: String,
    pub role: Option<Role>,
}
#[derive(Debug)]
pub struct WindowLayoutPlan {
    pub state: &'static str,
    pub usable_width: i64,
    pub panes: Vec<LayoutPane>,
    pub resizes: Vec<(String, i64)>,
}
pub fn plan_window_layout(
    width: i64,
    height: i64,
    zoomed: bool,
    mut panes: Vec<LayoutPane>,
) -> Option<WindowLayoutPlan> {
    use Role::*;
    if zoomed || width <= 0 || height <= 0 || !(1..=3).contains(&panes.len()) {
        return None;
    }
    panes.sort_by_key(|p| p.left);
    if panes
        .iter()
        .any(|p| p.dead || p.left < 0 || p.top != 0 || p.height != height)
    {
        return None;
    }
    let usable_width = width - (panes.len() as i64 - 1);
    if usable_width < MINIMUM_LAYOUT_USABLE_COLUMNS {
        return None;
    }
    let roles = panes.iter().map(|p| p.role).collect::<Option<Vec<_>>>()?;
    let (state, ratios): (_, &[f64]) = match roles.as_slice() {
        [Fleet] => ("fleet", &[]),
        [Fleet, Orc] => ("fleet-orc", &[0.5]),
        [Fleet, Nvim] => ("fleet-nvim", &[0.5]),
        [Fleet, Orc, Nvim] => ("fleet-orc-nvim", &[0.275, 0.225]),
        _ => return None,
    };
    let resizes = panes
        .iter()
        .zip(ratios)
        .map(|(pane, ratio)| {
            (
                pane.pane_id.clone(),
                (usable_width as f64 * ratio).round() as i64,
            )
        })
        .collect();
    Some(WindowLayoutPlan {
        state,
        usable_width,
        panes,
        resizes,
    })
}

fn integer(s: &str) -> Option<i64> {
    if s.trim_matches(crate::tmux::js_space).is_empty() {
        return Some(0);
    }
    let n = s.trim_matches(crate::tmux::js_space).parse::<f64>().ok()?;
    (n.fract() == 0.0).then_some(n as i64)
}
fn parse_panes(output: &str) -> Option<Vec<LayoutPane>> {
    output
        .split('\n')
        .filter(|l| !l.trim_matches(crate::tmux::js_space).is_empty())
        .map(|line| {
            let mut p = line.splitn(8, '\t');
            Some(LayoutPane {
                pane_id: p.next()?.trim_matches(crate::tmux::js_space).into(),
                dead: p.next()?.trim_matches(crate::tmux::js_space) != "0",
                left: integer(p.next()?)?,
                top: integer(p.next()?)?,
                height: integer(p.next()?)?,
                width: integer(p.next()?)?,
                current_command: p.next()?.trim_matches(crate::tmux::js_space).into(),
                start_command: p
                    .next()
                    .unwrap_or_default()
                    .trim_matches(crate::tmux::js_space)
                    .into(),
                role: None,
            })
        })
        .collect()
}
pub async fn rebalance_nvim_window(
    exec: &dyn Executor,
    window: &str,
    host: &str,
    ids: &[String],
    hook_cli: Option<&str>,
) -> Result<Option<WindowLayoutPlan>> {
    let output = tmux(
        exec,
        &[
            "display-message",
            "-p",
            "-t",
            window,
            NVIM_LAYOUT_WINDOW_FORMAT,
        ],
        Capture,
    )
    .await;
    if !output.success() {
        return Ok(None);
    }
    let mut fields = output
        .stdout
        .trim_matches(crate::tmux::js_space)
        .split('\t');
    let (Some(width), Some(height)) = (
        fields.next().and_then(integer),
        fields.next().and_then(integer),
    ) else {
        return Ok(None);
    };
    let zoomed = fields
        .next()
        .is_some_and(|s| !matches!(s.trim_matches(crate::tmux::js_space), "" | "0"));
    let listed = tmux(
        exec,
        &["list-panes", "-t", window, "-F", NVIM_LAYOUT_PANE_FORMAT],
        Capture,
    )
    .await;
    if !listed.success() {
        return Ok(None);
    }
    let Some(mut panes) = parse_panes(&listed.stdout) else {
        return Ok(None);
    };
    if panes.len() > 3 {
        return Ok(None);
    }
    let commands = panes
        .iter()
        .map(|p| format!("{}\t{}\t{}", p.pane_id, u8::from(p.dead), p.start_command))
        .collect::<Vec<_>>()
        .join("\n");
    let known = ids
        .iter()
        .filter_map(|id| find_live_orchestrator_pane(&commands, id))
        .collect::<std::collections::HashSet<_>>();
    for p in &mut panes {
        p.role = if p.pane_id == host {
            Some(Role::Fleet)
        } else if !p.dead && p.current_command == "nvim" {
            Some(Role::Nvim)
        } else if known.contains(p.pane_id.as_str()) {
            Some(Role::Orc)
        } else if let Some(cli) = hook_cli
            && !p.dead
            && starts_this_cli_attach(&p.start_command, cli).await
        {
            Some(Role::Orc)
        } else {
            None
        };
    }
    let Some(plan) = plan_window_layout(width, height, zoomed, panes) else {
        return Ok(None);
    };
    for (id, width) in &plan.resizes {
        let result = tmux(
            exec,
            &["resize-pane", "-t", id, "-x", &width.to_string()],
            Ignore,
        )
        .await;
        if !result.success() {
            return Err(Error::new("", format!("tmux failed to resize {id}")));
        }
    }
    Ok(Some(plan))
}
fn shell_words(command: &str) -> Option<Vec<String>> {
    let mut words = vec![];
    let mut word = String::new();
    let mut quote = None;
    let mut escaping = false;
    let mut started = false;
    for c in command.chars() {
        if escaping {
            word.push(c);
            escaping = false
        } else if c == '\\' && quote != Some('\'') {
            escaping = true
        } else if let Some(q) = quote {
            if q == c { quote = None } else { word.push(c) }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c)
        } else if crate::tmux::js_space(c) {
            if started {
                words.push(std::mem::take(&mut word));
                started = false
            }
            continue;
        } else if ";&|<>`$(){}".contains(c) {
            return None;
        } else {
            word.push(c)
        }
        started = true;
    }
    if escaping || quote.is_some() {
        return None;
    }
    if started {
        words.push(word)
    }
    Some(words)
}

pub async fn starts_this_cli_attach(command: &str, cli: &str) -> bool {
    let Some(words) = shell_words(command) else {
        return false;
    };
    for (i, pair) in words.windows(2).enumerate() {
        if pair[1] != "attach" {
            continue;
        }
        if pair[0] != cli {
            let Ok(path) = tokio::fs::canonicalize(&pair[0]).await else {
                continue;
            };
            if !tokio::fs::canonicalize(cli).await.is_ok_and(|p| p == path) {
                continue;
            }
        }
        let Some(id) = words.get(i + 2) else {
            return false;
        };
        if !crate::store::jobs::schema::uuid(id)
            || matches!(
                id.as_str(),
                "00000000-0000-0000-0000-000000000000" | "ffffffff-ffff-ffff-ffff-ffffffffffff"
            )
        {
            return false;
        }
        return match &words[i + 3..] {
            [] => true,
            [key, value] => {
                key == "--cockpit-return" && matches!(value.as_str(), "switch" | "detach")
            }
            _ => false,
        };
    }
    false
}
