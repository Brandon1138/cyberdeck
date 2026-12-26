//! The durable vocabulary. Every field here is written to disk, so a change
//! needs a new variant or a schema version, never a new meaning.
use crate::value::{ActId, Charter, Millis, Revision, Seat, Seq, Text};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stance", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Stance {
    Accept,
    Object { reason: Text },
    Abstain { reason: Text },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "act", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Act {
    /// Recorded for everyone. Obliges nobody and wakes nobody.
    Say {
        text: Text,
    },
    /// Each addressee owes a reply until it answers or the matter closes.
    Ask {
        to: BTreeSet<Seat>,
        text: Text,
    },
    Answer {
        ask: Seq,
        text: Text,
    },
    /// Supersedes any earlier proposal and carries its author's acceptance.
    Propose {
        text: Text,
    },
    Position {
        revision: Revision,
        position: Position,
    },
    /// Opener only.
    Withdraw {
        reason: Text,
    },
}
/// Nested so the stance keeps its own tag inside an act.
pub type Position = Stance;

/// Why a matter closed without agreement or full acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Cause {
    Deadline,
    ActLimit,
    SeatLost,
}

/// Where one seat stood when the matter closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "view", rename_all = "kebab-case", deny_unknown_fields)]
pub enum View {
    Accepted { seat: Seat },
    Objected { seat: Seat, reason: Text },
    Abstained { seat: Seat, reason: Text },
    Silent { seat: Seat },
    Vacant { seat: Seat },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Outcome {
    Acknowledged,
    Agreed {
        revision: Revision,
    },
    /// Someone declined the final proposal. The opener still has to settle it.
    Split {
        revision: Revision,
        cause: Cause,
        spread: Vec<View>,
    },
    /// Ran out before anyone declined. `spread` is empty without a proposal.
    Lapsed {
        cause: Cause,
        spread: Vec<View>,
    },
    Withdrawn {
        reason: Text,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Event {
    /// The opening text is an ask to every other seat.
    Opened {
        charter: Charter,
        text: Text,
        at: Millis,
    },
    Acted {
        id: ActId,
        by: Seat,
        body: Act,
        at: Millis,
    },
    /// The participant is gone and what it owed cannot be answered.
    Vacated {
        seat: Seat,
        at: Millis,
    },
    Closed {
        outcome: Outcome,
        at: Millis,
    },
    /// The opener's decision after a split.
    Settled {
        id: ActId,
        text: Text,
        at: Millis,
    },
}
impl Event {
    pub fn at(&self) -> Millis {
        match self {
            Self::Opened { at, .. }
            | Self::Acted { at, .. }
            | Self::Vacated { at, .. }
            | Self::Closed { at, .. }
            | Self::Settled { at, .. } => *at,
        }
    }
}
