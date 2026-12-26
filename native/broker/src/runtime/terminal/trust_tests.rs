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

// Codex 0.180.0 at 80 columns: a third footer key, and a path that wraps.
#[test]
fn codex_wrapped_path_and_quit_footer_are_one_trust_decision() {
    let screen = |path: &str| {
        format!(
            "\n  Folder access\n  {path}\n\n  Trust this folder? Codex can read, edit, and run files here, subject to your\n  permission settings. Folder settings can run code automatically, even\n  without a model request. Continue only if you trust these files. Your trust\n  decision will be saved.\n\n› 1. Trust and continue\n  2. Back to Agent Command Center\n\n  enter continue · esc back · ⌃c quit"
        )
    };
    let short = screen("/work/smoke.7S23f8");
    let dialog = folder_dialog("codex", &short).unwrap();
    assert_eq!(dialog.path, "/work/smoke.7S23f8");
    assert_eq!(dialog.selected_trust, Some(true));
    assert_eq!(dialog.decline, "Back to Agent Command Center");

    let wrapped = screen(
        "/work/.local/share/cyberdeck-501/workspace/f710c89b-496e-4011-b444-\n  eb4d880833ae",
    );
    let dialog = folder_dialog("codex", &wrapped).unwrap();
    assert_eq!(
        dialog.path,
        "/work/.local/share/cyberdeck-501/workspace/f710c89b-496e-4011-b444-eb4d880833ae"
    );
    assert_eq!(dialog.selected_trust, Some(true));
    let mut digest = ReplayDigest::new(65536);
    digest.append(&wrapped.replace('\n', "\r\n"));
    assert_eq!(
        digest.activity("codex"),
        ProviderTerminalActivity::NeedsInput
    );

    let two = screen("/work/one\n  /work/two");
    assert_eq!(folder_dialog("codex", &two).unwrap().selected_trust, None);
    let other = short.replace("Continue only if you trust these files. ", "");
    assert_eq!(folder_dialog("codex", &other).unwrap().selected_trust, None);
}
