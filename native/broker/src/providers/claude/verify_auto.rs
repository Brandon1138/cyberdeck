use crate::runtime::{
    contract::{ProviderSessionTerminal, RegistryError, Result},
    terminal::{
        InputScreen, ProviderTerminalActivity, claude_remote_status, folder_dialog,
        frame_input_ready, provider_terminal_activity,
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
        if line.chars().all(|c| "─━═╭╮╰╯┌┐└┘".contains(c)) || claude_remote_status(line)
        {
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

// A setup choice must never become evidence of Auto. These two dialogs
// precede the full-screen clear, so ignore the initial save/reset/restore
// sequence only when classifying a refusal. Never answer either prompt.
fn startup_dialog(replay: &[u8]) -> Option<RegistryError> {
    let mut screen = InputScreen::new();
    let raw = String::from_utf8_lossy(replay);
    screen.append(raw.strip_prefix("\x1b7\x1b[r\x1b8").unwrap_or(&raw));
    let frame = &screen.snapshot()?.text;
    if folder_dialog("claude", frame).is_some() {
        return Some(RegistryError::new(
            "CLAUDE_WORKSPACE_TRUST_REQUIRED",
            "Claude is waiting for folder trust. Review this exact folder in Claude Code before launching. No prompt sent.",
        ));
    }
    if frame.contains("Allow external CLAUDE.md file imports?")
        && frame.contains("No, disable external imports")
        && frame.contains("Yes, allow external imports")
        && frame
            .trim_end()
            .ends_with("enter to confirm · esc to disable")
    {
        return Some(RegistryError::new(
            "CLAUDE_EXTERNAL_IMPORT_DECISION_REQUIRED",
            "Claude is waiting for an external CLAUDE.md import decision. Review the imports in Claude Code. No prompt sent.",
        ));
    }
    None
}

pub(crate) async fn verify(terminal: &dyn ProviderSessionTerminal) -> Result<()> {
    let failure = |message| RegistryError::new("PROVIDER_PERMISSION_MODE_NOT_APPLIED", message);
    let mut replay = Bytes::new();
    let mut mode = None;
    let mut dialog = None;
    let mut previous = None;
    for attempt in 0..=150 {
        if attempt > 0 {
            terminal.wait(100).await;
        }
        let current = terminal.snapshot();
        if current != replay {
            mode = observed_mode(&current);
            dialog = if mode.is_none() {
                startup_dialog(&current)
            } else {
                None
            };
            replay = current;
        } else if let Some(error) = dialog.take() {
            return Err(error);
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

    // Sanitized empty UI captures. Keep the real cursor motion and redraws.
    fn capture(name: &str) -> String {
        let screens: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/claude-startup-2.1.353.json"
        ))
        .unwrap();
        screens[name].as_str().unwrap().to_owned()
    }

    #[test]
    fn claude_auto_survives_the_post_paint_version_query_only() {
        // Claude Code 2.1.353 probes the terminal after it paints the footer.
        assert_eq!(observed_mode(capture("ui").as_bytes()), Some(true));
        let frame = format!("{AUTO}\x1b[>0q\x1b[?u\x1b]7501;?\x07\x1b[c\x1b[H");
        assert_eq!(observed_mode(frame.as_bytes()), Some(true));
        for suffix in [
            "\x1b[>1q",
            "\x1b[>0;q",
            "\x1b[>0$q",
            "\x1b[?2026h",
            "\x1b[2J",
        ] {
            assert_ne!(
                observed_mode(format!("{frame}{suffix}").as_bytes()),
                Some(true)
            );
        }
        assert_ne!(
            observed_mode(format!("{PLAN}\x1b[>0q").as_bytes()),
            Some(true)
        );
    }

    #[test]
    fn claude_auto_ignores_the_remote_control_status_row() {
        // Recorded from Claude Code 2.1.358 with --remote-control. Every
        // orchestrator starts this way; workers never do.
        let screens: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/claude-remote-2.1.358.json"
        ))
        .unwrap();
        for name in ["connecting", "active", "fullscreen"] {
            let frame = screens[name].as_str().unwrap();
            assert_eq!(observed_mode(frame.as_bytes()), Some(true), "{name}");
        }
        assert_eq!(
            observed_mode(format!("{AUTO}\r\n/rc reconnecting…").as_bytes()),
            Some(true)
        );
        for row in ["/rc-other", "/rc needs a decision? yes", "/remote-control"] {
            assert_ne!(
                observed_mode(format!("{AUTO}\r\n{row}").as_bytes()),
                Some(true),
                "{row}"
            );
        }
        // The row is not evidence of a mode, and a draft above it still counts.
        assert_ne!(
            observed_mode(format!("{PLAN}\r\n/rc").as_bytes()),
            Some(true)
        );
        let draft = format!("{}\r\n/rc", AUTO.replace("❯ ", "❯ half typed"));
        let state = crate::runtime::terminal::terminal_composer_state("claude", &draft, None);
        assert!(state.occupied);
    }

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
    async fn claude_auto_reports_setup_decisions_without_typing_or_releasing_the_brief() {
        for (name, code) in [
            ("trust", "CLAUDE_WORKSPACE_TRUST_REQUIRED"),
            ("imports", "CLAUDE_EXTERNAL_IMPORT_DECISION_REQUIRED"),
        ] {
            let dialog = capture(name);
            let terminal = Fake {
                frames: vec![dialog.clone()],
                index: AtomicUsize::new(0),
            };
            let err = verify(&terminal).await.unwrap_err();
            assert_eq!(err.code, code);
            assert!(!err.message.contains("fixture"));
            assert_eq!(terminal.index.load(Ordering::Relaxed), 1);
            let redraw = Fake {
                frames: vec![dialog, AUTO.into()],
                index: AtomicUsize::new(0),
            };
            verify(&redraw).await.unwrap();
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
