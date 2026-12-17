use super::super::{ProviderError, Result};
use super::input::ProviderSessionTerminal;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, Copy)]
pub struct Timing {
    pub timeout: Duration,
    pub poll_interval: Duration,
}
impl Default for Timing {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(8),
            poll_interval: Duration::from_millis(50),
        }
    }
}
fn error(message: &str) -> ProviderError {
    ProviderError::coded("PROVIDER_PERMISSION_MODE_NOT_APPLIED", message)
}

async fn wait_for<T>(
    terminal: &mut impl ProviderSessionTerminal,
    timing: Timing,
    offset: usize,
    inspect: impl Fn(&[u8]) -> Option<T>,
    message: &str,
) -> Result<T> {
    let deadline = Instant::now() + timing.timeout;
    loop {
        if let Some(value) = inspect(terminal.snapshot().get(offset..).unwrap_or_default()) {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(error(message));
        }
        terminal.wait(timing.poll_interval).await?;
    }
}

pub async fn enable(terminal: &mut impl ProviderSessionTerminal, timing: Timing) -> Result<()> {
    wait_for(
        terminal,
        timing,
        0,
        |r| input_ready(r).then_some(()),
        "Composer input did not become ready before /run-everything setup",
    )
    .await?;
    let offset = terminal.snapshot().len();
    terminal.write(b"/run-everything\r")?;
    let result = verify(terminal, timing, offset).await;
    // The palette must also close on a failed or stale readback.
    terminal.write(b"\x1b")?;
    terminal.wait(timing.poll_interval).await?;
    result
}
async fn verify(
    terminal: &mut impl ProviderSessionTerminal,
    timing: Timing,
    offset: usize,
) -> Result<()> {
    let menu = wait_for(
        terminal,
        timing,
        offset,
        |r| {
            if input_ready(r) {
                Some(None)
            } else {
                run_everything_state(r).map(Some)
            }
        },
        "Composer did not return to input after committing /run-everything",
    )
    .await?;
    if let Some(enabled) = menu {
        terminal.write(if enabled { b"\x1b" } else { b"\r" })?;
        wait_for(
            terminal,
            timing,
            offset,
            |r| input_ready(r).then_some(()),
            "Composer did not return to input after selecting /run-everything",
        )
        .await?;
    }
    let fresh = terminal.snapshot().len();
    terminal.write(b"/")?;
    if !wait_for(
        terminal,
        timing,
        fresh,
        run_everything_state,
        "Composer did not expose /run-everything state for verification",
    )
    .await?
    {
        return Err(error(
            "Composer /run-everything setup failed: provider still reports manual mode",
        ));
    }
    Ok(())
}

fn plain(bytes: &[u8]) -> String {
    crate::runtime::terminal::plain_terminal_text(&String::from_utf8_lossy(bytes))
        .to_ascii_lowercase()
}

pub fn input_ready(replay: &[u8]) -> bool {
    let text = plain(replay);
    if text.contains("cursor is waiting for you") || text.contains("add a follow-up") {
        return true;
    }
    text.split('\n').any(|line| {
        let Some(rest) = line.trim().strip_prefix(['→', '›', '❯']) else {
            return false;
        };
        rest.is_empty()
            || rest.starts_with(char::is_whitespace)
                && rest
                    .split_whitespace()
                    .eq(["plan,", "search,", "build", "anything"])
    })
}

pub fn run_everything_state(replay: &[u8]) -> Option<bool> {
    let text = plain(replay);
    let mut last = None;
    let mut scan = text.as_str();
    while let Some((_, tail)) = scan.split_once("/run-everything") {
        scan = tail;
        let end = tail.char_indices().nth(249).map_or(tail.len(), |(i, _)| i);
        for (i, _) in tail[..end].match_indices("currently") {
            let rest = &tail[i + 9..];
            if !rest.starts_with(char::is_whitespace) {
                continue;
            }
            let rest = rest.trim_start();
            if let Some(suffix) = rest
                .strip_prefix("enabled")
                .or_else(|| rest.strip_prefix("disabled"))
            {
                last = Some(rest.starts_with("enabled"));
                scan = suffix;
                break;
            }
        }
    }
    last
}
