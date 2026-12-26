//! What each seat needs to know, derived from state rather than remembered.
//! Delivery is therefore recoverable: whatever is still reported here and was
//! never sent is what remains to send.
use crate::event::{Act, Event};
use crate::matter::{Matter, Phase, Reply};
use crate::value::{Millis, Revision, Seat, Seq};
use std::fmt;

/// Something only this seat can do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Owed {
    Reply {
        ask: Seq,
    },
    Position {
        revision: Revision,
    },
    /// Everyone has spoken and the proposal did not carry.
    Revise {
        revision: Revision,
    },
    /// Nobody else owes anything, so the opener has to move it on.
    Move {
        after: Seq,
    },
    Settle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Signal {
    Owed(Owed),
    /// Half the available time passed and it is still owed. Sent once.
    Reminder(Owed),
    Answered {
        ask: Seq,
        by: Seat,
    },
    Lost {
        ask: Seq,
        seat: Seat,
    },
    Outcome,
    Settled,
}

/// Stable: these are the delivery keys on disk.
impl fmt::Display for Owed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reply { ask } => write!(f, "reply:{}", ask.0),
            Self::Position { revision } => write!(f, "position:{}", revision.0),
            Self::Revise { revision } => write!(f, "revise:{}", revision.0),
            Self::Move { after } => write!(f, "move:{}", after.0),
            Self::Settle => f.write_str("settle"),
        }
    }
}
impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Owed(owed) => owed.fmt(f),
            Self::Reminder(owed) => write!(f, "remind:{owed}"),
            Self::Answered { ask, by } => write!(f, "answered:{}:{}", ask.0, by.0),
            Self::Lost { ask, seat } => write!(f, "lost:{}:{}", ask.0, seat.0),
            Self::Outcome => f.write_str("outcome"),
            Self::Settled => f.write_str("settled"),
        }
    }
}

impl Matter {
    /// Who has to act, on what, and since when. An open matter always has at
    /// least one entry, so no matter can wait with everybody expecting
    /// somebody else to go next.
    pub fn owed(&self) -> Vec<(Seat, Owed, Millis)> {
        if let Some(verdict) = self.verdict() {
            return if self.unsettled() {
                vec![(Seat::OPENER, Owed::Settle, verdict.at)]
            } else {
                vec![]
            };
        }
        let floor = self.floor();
        let mut owed = Vec::new();
        for (seq, ask) in &floor.asks {
            for (seat, reply) in &ask.replies {
                if *reply == Reply::Owed {
                    owed.push((*seat, Owed::Reply { ask: *seq }, ask.at));
                }
            }
        }
        if let Some(p) = &floor.proposal {
            let missing: Vec<_> = self
                .charter()
                .seats()
                .map(|(seat, _)| seat)
                .filter(|seat| !p.positions.contains_key(seat))
                .collect();
            let revision = p.revision;
            if missing.is_empty() {
                owed.push((p.by, Owed::Revise { revision }, p.moved));
            }
            owed.extend(
                missing
                    .into_iter()
                    .map(|seat| (seat, Owed::Position { revision }, p.at)),
            );
        }
        if owed.is_empty() {
            let (after, at) = floor.last_other;
            owed.push((Seat::OPENER, Owed::Move { after }, at));
        }
        owed
    }

    /// Everything worth waking a seat for at `now`, sent or not.
    pub fn signals(&self, now: Millis) -> Vec<(Seat, Signal)> {
        let mut signals: Vec<_> = self
            .owed()
            .into_iter()
            .flat_map(|(seat, owed, since)| {
                let end = match owed {
                    // A split has no deadline left. Allow the original span.
                    Owed::Settle => {
                        since.0 + self.charter().deadline().0.saturating_sub(self.opened().0)
                    }
                    _ => self.charter().deadline().0,
                };
                let half = since.0 + end.saturating_sub(since.0) / 2;
                let reminder = (now.0 >= half).then_some((seat, Signal::Reminder(owed)));
                [(seat, Signal::Owed(owed))].into_iter().chain(reminder)
            })
            .collect();
        match self.phase_ref() {
            Phase::Open => {
                for (seq, ask) in self.asks() {
                    for (seat, reply) in &ask.replies {
                        match reply {
                            Reply::Given(with) if self.is_answer(*with) => signals.push((
                                ask.by,
                                Signal::Answered {
                                    ask: *seq,
                                    by: *seat,
                                },
                            )),
                            Reply::Vacant => signals.push((
                                ask.by,
                                Signal::Lost {
                                    ask: *seq,
                                    seat: *seat,
                                },
                            )),
                            Reply::Given(_) | Reply::Owed => {}
                        }
                    }
                }
            }
            Phase::Closed(verdict) => {
                for (seat, _) in self.charter().seats() {
                    // The opener of an unsettled split is told by `Settle`.
                    let settling = seat == Seat::OPENER && self.unsettled();
                    if verdict.closer != Some(seat) && !settling && verdict.settlement.is_none() {
                        signals.push((seat, Signal::Outcome));
                    }
                    if verdict.settlement.is_some() && seat != Seat::OPENER {
                        signals.push((seat, Signal::Settled));
                    }
                }
            }
        }
        signals.retain(|(seat, _)| !self.is_vacant(*seat));
        signals.sort_unstable();
        signals
    }

    fn is_answer(&self, seq: Seq) -> bool {
        matches!(
            self.log().get(seq.0 as usize),
            Some(Event::Acted {
                body: Act::Answer { .. },
                ..
            })
        )
    }
}
