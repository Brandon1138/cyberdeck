//! A failed writable open still installs the TS best-effort recorder.
//! Keep one counter through recovery, post-commit observers and RPCs.
use super::*;

pub(crate) enum ActivityRecorder {
    Available(Box<AgentActivityStore>),
    Disabled { dropped: u64 },
}

impl From<Option<AgentActivityStore>> for ActivityRecorder {
    fn from(store: Option<AgentActivityStore>) -> Self {
        match store {
            Some(store) => Self::Available(Box::new(store)),
            None => Self::Disabled { dropped: 1 },
        }
    }
}

impl ActivityRecorder {
    pub(crate) fn capture_projection(&mut self, input: Value) -> Result<bool> {
        match self {
            Self::Available(store) => store.capture_projection(input),
            Self::Disabled { dropped } => {
                *dropped += 1;
                Err(StoreError::Invalid("ACTIVITY_CAPTURE_UNAVAILABLE"))
            }
        }
    }

    pub(super) fn note_gap(&mut self, key: Option<&str>) -> Result<()> {
        match self {
            Self::Available(store) => store.note_gap(key),
            Self::Disabled { dropped } => {
                *dropped += 1;
                Ok(())
            }
        }
    }
}
