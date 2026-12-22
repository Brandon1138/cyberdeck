use crate::runtime::{
    contract::{ProviderSessionTerminal, RegistryError, Result},
    terminal::{
        InputScreen, ProviderTerminalActivity, frame_input_ready, provider_terminal_activity,
    },
};
use bytes::Bytes;

// Only the current composer's own footer is evidence. A restored conversation
// may contain previous footers, quoted UI text or an erased startup frame.
fn observed_mode(replay: &[u8]) -> Option<bool> {
    let mut screen = InputScreen::new();
    let replay = String::from_utf8_lossy(replay);
    screen.append(&replay);
    let frame = &screen.snapshot()?.text;
    if !frame_input_ready("claude", frame)
        || provider_terminal_activity("claude", &replay) != ProviderTerminalActivity::AwaitingInput
    {
        return None;
    }
    let mut mode = None;
    for line in frame.lines().rev().map(str::trim) {
        if line
            .trim_start_matches(['│', '┃', '┆', '┊', '║', '▌', '▏', '▕'])
            .trim_start()
            .starts_with('❯')
        {
            return mode;
        }
        if line.chars().all(|c| "─━═╭╮╰╯┌┐└┘".contains(c)) {
            continue;
        }
        if mode.is_some() {
            return Some(false);
        }
        let lower = line.to_ascii_lowercase();
        if [
            "plan mode on",
            "accept edits on",
            "bypass permissions on",
            "manual mode on",
        ]
        .iter()
        .any(|mode| lower.contains(mode))
        {
            return Some(false);
        }
        let line = lower
            .strip_prefix("⏵⏵")
            .filter(|s| s.starts_with(char::is_whitespace))
            .unwrap_or(&lower);
        mode = Some(
            line.trim_start()
                .strip_prefix("auto mode on (shift+tab to cycle)")
                .is_some_and(|tail| tail.is_empty() || tail.starts_with(char::is_whitespace)),
        );
    }
    None
}

pub(crate) async fn verify(terminal: &dyn ProviderSessionTerminal) -> Result<()> {
    let failure = |message| RegistryError::new("PROVIDER_PERMISSION_MODE_NOT_APPLIED", message);
    let mut replay = Bytes::new();
    let mut mode = None;
    let mut previous = None;
    for attempt in 0..=150 {
        if attempt > 0 {
            terminal.wait(100).await;
        }
        let current = terminal.snapshot();
        if current != replay {
            mode = observed_mode(&current);
            replay = current;
        }
        match (mode, previous) {
            (Some(true), Some(true)) => return Ok(()),
            (Some(false), Some(false)) => {
                return Err(failure(
                    "Claude did not enter native Auto. Check the CLI and model's Auto availability.",
                ));
            }
            _ => previous = mode,
        }
    }
    Err(failure(
        "Claude native Auto could not be verified on a ready composer within 15 seconds. Check startup dialogs and Auto availability.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::claude::ClaudeProviderAdapter;
    use crate::runtime::contract::ProviderSessionAdapter;
    use futures::future::BoxFuture;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const AUTO: &str = "\x1b[2J\x1b[HClaude Code\x1b[4;1H❯ \x1b[5;1H────────────────\x1b[6;1H⏵⏵ auto mode on (shift+tab to cycle) ◈ max · /effort";
    const PLAN: &str = "❯ \r\n⏸ plan mode on (shift+tab to cycle)";

    struct Fake {
        frames: Vec<String>,
        index: AtomicUsize,
    }

    impl ProviderSessionTerminal for Fake {
        fn snapshot(&self) -> Bytes {
            let i = self
                .index
                .load(Ordering::Relaxed)
                .min(self.frames.len() - 1);
            Bytes::copy_from_slice(self.frames[i].as_bytes())
        }
        fn write(&self, _: Bytes) -> Result<()> {
            panic!("mode verification must never type")
        }
        fn wait(&self, _: u64) -> BoxFuture<'_, ()> {
            self.index.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn claude_auto_checks_the_fresh_idle_composer_without_typing() {
        let adapter =
            ClaudeProviderAdapter::new(Default::default(), Default::default(), Default::default());
        let terminal = |frames| Fake {
            frames,
            index: AtomicUsize::new(0),
        };
        let ok = terminal(vec!["Loading…".into(), AUTO.into()]);
        adapter.verify_launch(&ok).await.unwrap();
        assert_eq!(ok.index.load(Ordering::Relaxed), 2);
        adapter
            .verify_launch(&terminal(vec![AUTO.replace("⏵⏵ ", "")]))
            .await
            .unwrap();
        for bad in [
            PLAN.to_owned(),
            format!("{AUTO}\x1b[2;1Hesc to interrupt"),
            format!("{AUTO}   plan mode on (shift+tab to cycle)"),
            String::new(),
            "❯ \r\n? for shortcuts".into(),
            AUTO.replace("auto mode", "accept edits"),
            AUTO.replace("auto mode", "bypass permissions"),
            AUTO.replace("❯ ", "❯ occupied"),
            format!("{AUTO}\x1b[2J\x1b[H{PLAN}"),
            format!("{AUTO}\x1b[6;1H\x1b[2K? for shortcuts"),
            format!("{AUTO}\r\nDo you trust this folder?"),
            format!("{AUTO}\r\n❯ \r\n? for shortcuts"),
        ] {
            let current = terminal(vec![AUTO.into(), bad]);
            assert_eq!(
                adapter.verify_launch(&current).await.unwrap_err().code,
                "PROVIDER_PERMISSION_MODE_NOT_APPLIED"
            );
        }
    }

    #[test]
    fn claude_auto_preserves_explicit_boundaries_and_disallows_enter_plan_mode() {
        let root = tempfile::tempdir().unwrap();
        let adapter =
            ClaudeProviderAdapter::new(Default::default(), root.path().into(), root.path().into());
        for kind in ["worker", "orchestrator"] {
            for mode in [None, Some("prompt"), Some("auto")] {
                let mut record = json!({"id":"fixture","provider":"claude","kind":kind,"sandbox":"workspace-write","cwd":root.path(),"model":"opus"});
                if let Some(mode) = mode {
                    record["approvalMode"] = mode.into();
                }
                assert!(adapter.defer_initial_prompt(&record));
                for plan in [
                    adapter.build_launch_spec(&record, None),
                    adapter.build_resume_spec(&record),
                ] {
                    let args = plan.unwrap().launch.args;
                    assert_eq!(args.iter().filter(|v| *v == "--permission-mode").count(), 1);
                    assert!(args.windows(2).any(|p| p == ["--permission-mode", "auto"]));
                    assert!(args.iter().any(|a| a.contains("EnterPlanMode")));
                    assert!(!args.iter().any(|a| a == "--allowedTools"
                        || a.contains("bypass")
                        || a.contains("skip-permissions")));
                }
                record["sandbox"] = "read-only".into();
                record["executor"] = "orbstack-container".into();
                record["cwd"] = "/workspace".into();
                for plan in [
                    adapter.build_launch_spec(&record, None),
                    adapter.build_resume_spec(&record),
                ] {
                    assert_eq!(plan.err().unwrap().code, "PROVIDER_SANDBOX_UNSUPPORTED");
                }
            }
        }
    }
}
