//! Read the visible menu, never the concatenation of terminal writes. Detection
//! can name a changed dialog, but only a verified pair of rows has a key map.
use super::{collapse, units};
use std::borrow::Cow;

pub(crate) struct FolderDialog<'a> {
    pub evidence: String,
    pub path: Cow<'a, str>,
    pub selected_trust: Option<bool>,
    pub decline: &'static str,
    pub end: usize,
}

fn row(s: &str) -> (bool, &str) {
    match s.strip_prefix(['❯', '›', '>']) {
        Some(rest) => (true, rest.trim_start()),
        None => (false, s),
    }
}

const CODEX_WARNING: &str = "Trust this folder? Codex can read, edit, and run files here, subject to your permission settings. Folder settings can run code automatically, even without a model request. Continue only if you trust these files. Your trust decision will be saved.";

fn confirm(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().replace('•', "·").as_str(),
        "enter to confirm"
            | "enter confirms"
            | "enter to confirm · esc to cancel"
            | "enter confirms · esc cancels"
            | "↑/↓ to select · enter to confirm"
            | "↑/↓ to select · enter to confirm · esc to cancel"
    )
}

pub(crate) fn folder_dialog<'a>(provider: &str, screen: &'a str) -> Option<FolderDialog<'a>> {
    let claude = provider == "claude";
    let title = match provider {
        "claude" => "Trust this folder?",
        "codex" => "Folder access",
        _ => return None,
    };
    let screen = screen.trim_end();
    if !screen.contains(title) {
        return None;
    }
    let mut lines = screen
        .lines()
        .rev()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut body = Vec::new();
    let mut size = 0;
    loop {
        let line = lines.next()?;
        size += units(line) + 1;
        if size > 1600 || body.len() >= 32 {
            return None;
        }
        body.push(line);
        if line == title {
            break;
        }
    }
    body.reverse();
    if !body.get(1)?.starts_with('/') {
        return None;
    }
    // Codex wraps a long path over several rows, breaking after a hyphen or at
    // the pane edge. Rejoin them; callers still compare the exact folder.
    let text_at = if claude {
        2
    } else {
        body.iter()
            .position(|s| s.starts_with("Trust this folder?"))
            .filter(|&i| i >= 2)?
    };
    let path = match &body[1..text_at] {
        [path] => Cow::Borrowed(*path),
        rows => Cow::Owned(rows.concat()),
    };
    // A second absolute path is another folder, not a continuation.
    let one_path = !body[2..text_at].iter().any(|s| s.starts_with('/'));
    let evidence = body.join("\n");
    let last = *body.last()?;
    let footer = confirm(last)
        || !claude
            && matches!(
                last.to_ascii_lowercase().replace('•', "·").as_str(),
                "enter continue · esc back"
                    | "enter continue · esc quit"
                    | "enter continue · esc cancel"
                    | "enter continue · esc back · ⌃c quit"
                    | "enter continue and create sandbox · esc quit"
                    | "enter continue"
                    | "press enter to continue"
            );
    if footer {
        body.pop();
    }
    if body.len() < text_at + 3 {
        return None;
    }
    let (a, first) = row(body[body.len() - 2]);
    let (b, second) = row(body[body.len() - 1]);
    let message = collapse(&body[text_at..body.len() - 2].join(" "));
    let (valid, decline) = if claude {
        if !footer
            || !(first == "No, exit"
                || second == "Yes, I trust this folder"
                || first == "Yes, I trust this folder")
        {
            return None;
        }
        (
            message == "Files here can run code without asking."
                && first == "No, exit"
                && second == "Yes, I trust this folder",
            "No, exit",
        )
    } else {
        if !message.starts_with("Trust this folder?")
            || !(first.starts_with("1.") && second.starts_with("2.")
                || first.starts_with("2.") && second.starts_with("1."))
        {
            return None;
        }
        let decline = match second {
            "2. Back to Agent Command Center" => "Back to Agent Command Center",
            "2. Keep current directory" => "Keep current directory",
            "2. Quit" => "Quit",
            _ => "",
        };
        (
            matches!(message.as_str(), "Trust this folder?" | CODEX_WARNING)
                && first == "1. Trust and continue"
                && !decline.is_empty(),
            decline,
        )
    };
    Some(FolderDialog {
        selected_trust: (valid && one_path && a != b && units(&evidence) <= 1000)
            .then_some(if claude { b } else { a }),
        evidence,
        path,
        decline,
        end: screen.len(),
    })
}
