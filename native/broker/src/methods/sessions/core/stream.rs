//! Headless activity is independent of report acceptance. A split line or
//! tool echo cannot announce progress, and a result is not proof of success.
use super::{ProviderTerminalActivity as Activity, jsjson};

const LIMIT: usize = 1024 * 1024;
#[derive(Default)]
pub(super) struct Stream {
    partial: Vec<u8>,
    oversized: bool,
    activity: Activity,
}
impl Stream {
    pub(super) fn observe(&mut self, data: &[u8]) -> Activity {
        for piece in data.split_inclusive(|c| *c == b'\n') {
            let complete = piece.ends_with(b"\n");
            let body = &piece[..piece.len() - usize::from(complete)];
            if !self.oversized && self.partial.len() + body.len() <= LIMIT {
                self.partial.extend_from_slice(body);
            } else {
                self.partial.clear();
                self.oversized = true;
                self.activity = Activity::Unknown;
            }
            if !complete {
                continue;
            }
            if !self.oversized
                && let Ok(row) = jsjson::parse_slice(&self.partial)
            {
                if row["type"] == "assistant" && row["message"]["role"] == "assistant" {
                    self.activity = Activity::Working;
                } else if row["type"] == "result" {
                    self.activity = Activity::Unknown;
                }
            }
            self.partial.clear();
            self.oversized = false;
        }
        self.activity
    }
}

#[test]
fn headless_activity_uses_complete_model_frames_only() {
    use Activity::*;
    let mut stream = Stream::default();
    assert_eq!(
        stream.observe(b"{\"type\":\"assistant\",\"message\":{\"role\":\"user\"}}\n"),
        Unknown
    );
    let frame = "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"text\":\"🪐\"}}\n"
        .as_bytes();
    for b in &frame[..frame.len() - 1] {
        assert_eq!(stream.observe(&[*b]), Unknown);
    }
    assert_eq!(stream.observe(b"\n"), Working);
    assert_eq!(stream.observe(b"not-json\n{\"type\":\"result\"}"), Working);
    assert_eq!(stream.observe(b"\n"), Unknown);
    assert_eq!(stream.observe(&vec![b'a'; LIMIT + 1]), Unknown);
    assert_eq!(stream.observe(frame), Unknown);
    assert_eq!(stream.observe(frame), Working);
}
