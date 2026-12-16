use super::*;
use crate::tmux::{Mode::Capture, host_window_id, tmux};
use tokio::time::{Duration, Instant, sleep};

pub const NVIM_PANE_FORMAT: &str = "#{pane_id}\t#{pane_dead}\t#{pane_current_command}";
pub const NVIM_SPLIT_TARGET_FORMAT: &str = "#{pane_id}\t#{pane_dead}\t#{pane_right}";
pub const NVIM_LAYOUT_PANE_FORMAT: &str = "#{pane_id}\t#{pane_dead}\t#{pane_left}\t#{pane_top}\t#{pane_height}\t#{pane_width}\t#{pane_current_command}\t#{pane_start_command}";
pub const NVIM_SPAWN_TIMEOUT_MS: u64 = 5000;
pub const NVIM_SPAWN_POLL_INTERVAL_MS: u64 = 50;

pub fn find_nvim_pane(output: &str) -> Option<&str> {
    output.split('\n').find_map(|line| {
        let mut fields = line.splitn(3, '\t');
        let id = fields.next()?.trim_matches(crate::tmux::js_space);
        (fields.next()?.trim_matches(crate::tmux::js_space) == "0"
            && fields.next()?.trim_matches(crate::tmux::js_space) == "nvim")
            .then_some(id)
    })
}
pub fn rightmost_pane(output: &str) -> Option<&str> {
    let mut best = None;
    for line in output.split('\n') {
        let mut fields = line.split('\t');
        let (Some(id), Some(dead), Some(edge)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if dead.trim_matches(crate::tmux::js_space) != "0" {
            continue;
        }
        let right = if edge.trim_matches(crate::tmux::js_space).is_empty() {
            0.0
        } else {
            edge.trim_matches(crate::tmux::js_space)
                .parse::<f64>()
                .unwrap_or(f64::NAN)
        };
        if right.is_finite() && best.is_none_or(|(_, last)| right > last) {
            best = Some((id.trim_matches(crate::tmux::js_space), right))
        }
    }
    best.map(|(id, _)| id)
}
pub struct NvimPane {
    pub pane_id: String,
    pub address: String,
}
pub type Exists<'a> = &'a (dyn Fn(&str) -> bool + Sync);
pub struct NvimOpenOptions<'a> {
    pub host_pane_id: &'a str,
    pub uid: u32,
    pub nvim_path: &'a str,
    pub spawn_path: Option<&'a str>,
    pub socket_exists: Option<Exists<'a>>,
    pub worktree_exists: Option<Exists<'a>>,
    pub timeout_ms: u64,
    pub poll_interval_ms: u64,
    /// None disables layout. Some(&[]) enables layout with no known orchestrators.
    pub layout: Option<&'a [String]>,
}
impl<'a> NvimOpenOptions<'a> {
    pub fn new(host_pane_id: &'a str) -> Self {
        Self {
            host_pane_id,
            uid: nix::unistd::getuid().as_raw(),
            nvim_path: "nvim",
            spawn_path: None,
            socket_exists: None,
            worktree_exists: None,
            timeout_ms: NVIM_SPAWN_TIMEOUT_MS,
            poll_interval_ms: NVIM_SPAWN_POLL_INTERVAL_MS,
            layout: None,
        }
    }
}
async fn exists(path: &str, check: Option<Exists<'_>>) -> bool {
    if let Some(check) = check {
        return check(path);
    }
    tokio::fs::try_exists(jsjson::node_utf8(path).as_ref())
        .await
        .unwrap_or(false)
}
pub async fn discover_nvim_pane(
    exec: &dyn Executor,
    opt: &NvimOpenOptions<'_>,
) -> Result<NvimPane> {
    let window = host_window_id(exec, opt.host_pane_id).await?;
    let panes = tmux(
        exec,
        &["list-panes", "-t", &window, "-F", NVIM_PANE_FORMAT],
        Capture,
    )
    .await
    .require("inspect the window Fleet is running in")?;
    let found = find_nvim_pane(&panes);
    let pane_id = if let Some(id) = found {
        id.into()
    } else {
        let geometry = tmux(
            exec,
            &["list-panes", "-t", &window, "-F", NVIM_SPLIT_TARGET_FORMAT],
            Capture,
        )
        .await
        .require("measure the window Fleet is running in")?;
        let target = rightmost_pane(&geometry).unwrap_or(opt.host_pane_id);
        let mut args = vec!["split-window", "-h"];
        if opt.layout.is_some() {
            args.extend(["-l", "50%"])
        }
        args.extend([
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            target,
            opt.spawn_path.unwrap_or(opt.nvim_path),
        ]);
        let output = tmux(exec, &args, Capture)
            .await
            .require("open an nvim pane in the window Fleet is running in")?;
        let id = output.trim_matches(crate::tmux::js_space);
        if pane_index(id).is_none() {
            let detail = if id.is_empty() { "no output" } else { id };
            return Err(Error::new(
                "NVIM_SPAWN_UNIDENTIFIED",
                format!("tmux did not name the nvim pane it created: {detail}"),
            ));
        }
        id.to_owned()
    };
    if let Some(ids) = opt.layout {
        rebalance_nvim_window(exec, &window, opt.host_pane_id, ids, None).await?;
    }
    let address = nvim_server_address(&pane_id, opt.uid)?;
    if found.is_none() {
        let start = Instant::now();
        while !exists(&address, opt.socket_exists).await {
            if start.elapsed() >= Duration::from_millis(opt.timeout_ms) {
                return Err(Error::new(
                    "NVIM_SPAWN_NOT_SERVING",
                    format!(
                        "Started nvim in this window, but nothing was listening on {address}. Add `require(\"cyberdeck\").listen()` to your nvim config."
                    ),
                ));
            }
            sleep(Duration::from_millis(opt.poll_interval_ms)).await;
        }
    }
    Ok(NvimPane { pane_id, address })
}
pub async fn open_worktree_in_nvim(
    exec: &dyn Executor,
    opt: &NvimOpenOptions<'_>,
    session: &Value,
) -> Result<Value> {
    let path = session["cwd"].as_str().unwrap_or_default();
    let id = session["id"].as_str().unwrap_or_default();
    let mut opened = open(
        exec,
        opt,
        id,
        path,
        &worktree_subject(session),
        is_worker_live(session),
        false,
    )
    .await?;
    opened["sessionId"] = id.into();
    opened["worktree"] = path.into();
    Ok(opened)
}
pub async fn open_checkout_in_nvim(
    exec: &dyn Executor,
    opt: &NvimOpenOptions<'_>,
    checkout: &str,
    sessions: &[Value],
) -> Result<Value> {
    let subject = checkout
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let mut opened = open(
        exec,
        opt,
        &checkout_identity(checkout),
        checkout,
        subject,
        is_checkout_occupied(checkout, sessions),
        true,
    )
    .await?;
    opened["checkout"] = checkout.into();
    Ok(opened)
}
async fn open(
    exec: &dyn Executor,
    opt: &NvimOpenOptions<'_>,
    id: &str,
    path: &str,
    subject: &str,
    live: bool,
    checkout: bool,
) -> Result<Value> {
    if !exists(path, opt.worktree_exists).await {
        let (code, kind) = if checkout {
            ("CHECKOUT_MISSING", "checkout")
        } else {
            ("WORKTREE_MISSING", "worktree")
        };
        return Err(Error::new(
            code,
            format!("The {kind} {path} is no longer on disk, so there is nothing to open"),
        ));
    }
    let pane = discover_nvim_pane(exec, opt).await?;
    let changes = worktree_changes(exec, path).await?;
    let request = worktree_request(id, path, subject, live, &changes)?;
    call_nvim(
        exec,
        opt.nvim_path,
        &pane.address,
        EntryPoint::Open,
        &request,
    )
    .await?;
    Ok(
        json!({"paneId":pane.pane_id,"address":pane.address,"entries":changes.changes.len(),"live":live,"baseline":changes.baseline}),
    )
}
