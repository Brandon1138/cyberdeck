use super::*;
use crate::jsjson;

#[test]
fn compact_trust_both_selections_own_the_input_surface() {
    let cases = jsjson::parse(include_str!(
        "../../../../../tests/fixtures/compact-trust.json"
    ))
    .unwrap();
    for provider in ["claude", "codex"] {
        for frame in cases[provider].as_array().unwrap() {
            let mut digest = ReplayDigest::new(65536);
            for byte in frame.as_str().unwrap().bytes() {
                digest.append_bytes(&[byte]);
            }
            let activity = digest.activity(provider);
            assert_eq!(activity, ProviderTerminalActivity::NeedsInput, "{frame}");
            let composer = digest.composer(provider, activity);
            assert!(
                composer.modal_open && !composer.occupied && composer.input_ready == Some(false)
            );
        }
    }
}

#[test]
fn compact_trust_never_guesses_changed_choices_or_a_stale_screen() {
    let cases = jsjson::parse(include_str!(
        "../../../../../tests/fixtures/compact-trust.json"
    ))
    .unwrap();
    for provider in ["claude", "codex"] {
        let frame = cases[provider][0].as_str().unwrap();
        let mut lines = frame.lines().collect::<Vec<_>>();
        lines.swap(3, 4);
        let reversed = lines.join("\n");
        for changed in [
            reversed,
            frame.replace(['❯', '›'], " "),
            frame.replace("\n  ", "\n❯ "),
            frame.replace("/repo/work tree", "/repo/work tree\n/repo"),
            frame.replace("Trust this folder?", "Trust this folder?\nTrust all hooks"),
        ] {
            assert!(
                folder_dialog(provider, &changed).is_none_or(|d| d.selected_trust.is_none()),
                "{changed}"
            );
        }
        let mut digest = ReplayDigest::new(65536);
        digest.append(frame);
        let before = folder_dialog(provider, digest.input_frame_text()).unwrap();
        assert_eq!(before.selected_trust, Some(provider == "codex"));
        let marker = if provider == "claude" { "❯" } else { "›" };
        digest.append(&format!("\x1b[4;1H \x1b[5;1H{marker}"));
        let after = folder_dialog(provider, digest.input_frame_text()).unwrap();
        assert_eq!(after.selected_trust, Some(provider == "claude"));
        digest.append("\x1b[2J\x1b[HWorking…");
        assert!(folder_dialog(provider, digest.input_frame_text()).is_none());
        assert_ne!(
            digest.activity(provider),
            ProviderTerminalActivity::NeedsInput
        );
    }
}
