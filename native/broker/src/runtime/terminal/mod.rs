//! Terminal interpretation. Coordinates and all TS limits are UTF-16 code units.
mod activity;
mod composer;
mod control;
mod cursor;
mod dialogs;
mod digest;
mod liveness;
mod screen;
mod text;
mod trust;
mod width;
pub use super::contract::{
    BoundedReplayTail, ComposerObservation, ProviderTerminalActivity, ProviderWorkCycle,
};
pub use activity::{marker_terminal_activity, provider_terminal_activity};
pub(crate) use composer::claude_remote_status;
pub use composer::{frame_composer_state, frame_input_ready, terminal_composer_state};
pub use control::{plain_terminal_text, strip_terminal_control};
pub(crate) use dialogs::antigravity_review;
pub use dialogs::blocked_prompt_index_in_tail;
pub use digest::*;
pub use liveness::*;
pub use screen::{InputScreen, RenderedTerminalScreen};
pub use text::*;
pub(crate) use trust::folder_dialog;

fn units(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.encode_utf16().count()
    }
}
fn braille(c: char) -> bool {
    ('\u{2800}'..='\u{28ff}').contains(&c)
}
fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}
fn starts_word(line: &str, prefix: &str) -> bool {
    line.strip_prefix(prefix)
        .is_some_and(|s| !s.starts_with(word))
}
fn contains_word(line: &str, needle: &str) -> bool {
    line.match_indices(needle)
        .any(|(i, _)| !line[..i].ends_with(word) && !line[i + needle.len()..].starts_with(word))
}
fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod trust_tests;
