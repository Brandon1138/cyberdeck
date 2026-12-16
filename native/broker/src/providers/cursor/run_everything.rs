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

// P2-MERGE(rt-spine): use plainTerminalText here. OSC titles are not composer text.
fn plain(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if b == 27 && i < bytes.len() {
            let c = bytes[i];
            if c == b']' {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != 7 && !bytes[j..].starts_with(b"\x1b\\") {
                    j += 1;
                }
                if j < bytes.len() {
                    i = j + if bytes[j] == 7 { 1 } else { 2 };
                    continue;
                }
            }
            if c == b'[' {
                let mut j = i + 1;
                while bytes.get(j).is_some_and(|c| (0x30..=0x3f).contains(c)) {
                    j += 1;
                }
                while bytes.get(j).is_some_and(|c| (0x20..=0x2f).contains(c)) {
                    j += 1;
                }
                if let Some(&end @ 0x40..=0x7e) = bytes.get(j) {
                    if matches!(end, b'C' | b'G') && bytes[i + 1..j].iter().all(u8::is_ascii_digit)
                    {
                        out.push(b' ');
                    }
                    i = j + 1;
                    continue;
                }
            }
            if matches!(c, b'(' | b')')
                && bytes
                    .get(i + 1)
                    .is_some_and(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
            {
                i += 2;
            } else if (b'@'..=b'_').contains(&c) {
                i += 1;
            }
        } else if b == b'\r' {
            if bytes.get(i) != Some(&b'\n') {
                out.push(b'\n');
            }
        } else if !b.is_ascii_control() || matches!(b, b'\t' | b'\n') {
            out.push(b.to_ascii_lowercase());
        }
    }
    String::from_utf8_lossy(&out).into_owned()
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
