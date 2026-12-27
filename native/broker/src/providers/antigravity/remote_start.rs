//! `agy --remote-control` runs its own `/remote-control` command once the first
//! composer is drawn. Whatever is already typed, or was passed as the initial
//! prompt, is discarded when that command prints its answer. An orchestrator's
//! first message therefore waits for the answer and a clean composer after it.
use crate::runtime::{
    contract::{ProviderSessionTerminal, RegistryError, Result},
    terminal::{
        InputScreen, ProviderTerminalActivity, frame_input_ready, provider_terminal_activity,
    },
};

const POLL_MS: u64 = 100;
const LIMIT: usize = 300;
const STABLE: usize = 5;

fn settled(replay: &[u8]) -> bool {
    let replay = String::from_utf8_lossy(replay);
    let mut screen = InputScreen::new();
    screen.append(&replay);
    let Some(frame) = screen.snapshot().map(|s| s.text.clone()) else {
        return false;
    };
    let mut lines = frame.lines().map(str::trim);
    // The command row alone can still be running. Any answer below it, a
    // failure included, means that it can no longer clear the composer.
    lines.any(|s| s == "> /remote-control")
        && lines.any(|s| s.starts_with('⎿'))
        && frame_input_ready("antigravity", &frame)
        && provider_terminal_activity("antigravity", &replay)
            == ProviderTerminalActivity::AwaitingInput
}

pub(crate) async fn wait(terminal: &dyn ProviderSessionTerminal) -> Result<()> {
    let mut stable = 0;
    for _ in 0..LIMIT {
        stable = if settled(&terminal.snapshot()) {
            stable + 1
        } else {
            0
        };
        if stable == STABLE {
            return Ok(());
        }
        terminal.wait(POLL_MS).await;
    }
    Err(RegistryError::new(
        "ANTIGRAVITY_REMOTE_CONTROL_NOT_READY",
        "Antigravity did not finish starting Remote Control within 30 seconds. No prompt sent.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Sanitized recording of agy 1.6.4 before and after the command answers.
    fn capture(name: &str) -> String {
        let screens: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/antigravity-remote-1.6.4.json"
        ))
        .unwrap();
        screens[name].as_str().unwrap().to_owned()
    }

    struct Fake(Vec<String>, AtomicUsize);
    impl ProviderSessionTerminal for Fake {
        fn snapshot(&self) -> Bytes {
            let i = self.1.load(Ordering::Relaxed).min(self.0.len() - 1);
            Bytes::copy_from_slice(self.0[i].as_bytes())
        }
        fn write(&self, _: Bytes) -> Result<()> {
            panic!("waiting must never type")
        }
        fn wait(&self, _: u64) -> BoxFuture<'_, ()> {
            self.1.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn the_first_message_waits_for_remote_control_to_answer() {
        let (starting, active) = (capture("starting"), capture("active"));
        // The composer is already drawn here, but text sent to it is lost.
        assert!(!settled(starting.as_bytes()));
        assert!(settled(active.as_bytes()));
        assert!(!settled(
            format!("{active}\x1b[2J\x1b[H> /remote-control\r\n").as_bytes()
        ));
        let ok = Fake(vec![starting.clone(), starting.clone(), active], 0.into());
        wait(&ok).await.unwrap();
        assert_eq!(ok.1.load(Ordering::Relaxed), 2 + STABLE - 1);
        let never = Fake(vec![starting], 0.into());
        assert_eq!(
            wait(&never).await.unwrap_err().code,
            "ANTIGRAVITY_REMOTE_CONTROL_NOT_READY"
        );
    }
}
