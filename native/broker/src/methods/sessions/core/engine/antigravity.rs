//! A provider Stop can precede the end of another hook's animation.
use super::{Duration, Instant, QUIET};

const MAX_WAIT: Duration = Duration::from_secs(30);

pub(super) struct Redraw {
    turn: u64,
    revision: u64,
    changed: Instant,
    first: Instant,
}

impl Redraw {
    /// Wait for quiet when the input field is unavailable. A missing final
    /// redraw cannot permanently withhold an already verified result.
    pub(super) fn defer(slot: &mut Option<Self>, turn: u64, revision: u64, now: Instant) -> bool {
        let stamp = slot.get_or_insert(Self {
            turn,
            revision,
            changed: now,
            first: now,
        });
        if stamp.turn != turn {
            *stamp = Self {
                turn,
                revision,
                changed: now,
                first: now,
            };
        }
        if stamp.revision != revision {
            stamp.revision = revision;
            stamp.changed = now;
        }
        now.duration_since(stamp.changed) < QUIET && now.duration_since(stamp.first) < MAX_WAIT
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stop_deferral_tracks_output_per_turn_and_ends_on_quiet_or_deadline() {
        let start = Instant::now();
        let mut state = None;
        let mut pending = |turn, revision, milliseconds| {
            Redraw::defer(
                &mut state,
                turn,
                revision,
                start + Duration::from_millis(milliseconds),
            )
        };
        assert!(pending(1, 1, 0));
        assert!(pending(1, 2, 1_500));
        assert!(pending(1, 2, 2_999));
        assert!(!pending(1, 2, 3_000));
        assert!(pending(2, 2, 30_000));
        assert!(pending(2, 9, 59_999));
        assert!(!pending(2, 10, 60_000));
    }
}
