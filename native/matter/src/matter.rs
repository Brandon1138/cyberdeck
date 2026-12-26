use crate::event::{Act, Cause, Event, Outcome, Stance, View};
use crate::value::{ActId, Charter, Millis, Revision, Rule, Seat, Seq, Text};
use std::collections::{BTreeMap, BTreeSet};

/// The log contradicts the rules. Never repaired, never guessed around.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Matter log is corrupt at event {}: {reason}", at.0)]
pub struct Corrupt {
    pub at: Seq,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("This matter is closed")]
    Closed,
    #[error("This matter passed its deadline")]
    Overdue,
    #[error("That act ID already records a different act")]
    ActIdReused,
    #[error("That seat is not part of this matter")]
    UnknownSeat,
    #[error("This seat was recorded as lost and can no longer act here. Open a new matter")]
    SeatVacant,
    #[error("Address an ask to at least one other occupied seat")]
    NoAddressee,
    #[error("No ask with that number is waiting for your reply")]
    NotOwed,
    #[error("This matter closes on acknowledgement, so it takes no proposals or positions")]
    RuleForbids,
    #[error("There is no proposal to take a position on")]
    NoProposal,
    #[error("That proposal was superseded. Read revision {} before taking a position", current.0)]
    StaleRevision { current: Revision },
    #[error("Only the seat that opened this matter can do that")]
    OpenerOnly,
    #[error("Only a split that has not been settled can be settled")]
    NotSettleable,
}
impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Closed => "MATTER_CLOSED",
            Self::Overdue => "MATTER_OVERDUE",
            Self::ActIdReused => "MATTER_ACT_ID_REUSED",
            Self::UnknownSeat => "MATTER_SEAT_UNKNOWN",
            Self::SeatVacant => "MATTER_SEAT_VACANT",
            Self::NoAddressee => "MATTER_NO_ADDRESSEE",
            Self::NotOwed => "MATTER_REPLY_NOT_OWED",
            Self::RuleForbids => "MATTER_RULE_FORBIDS",
            Self::NoProposal => "MATTER_NO_PROPOSAL",
            Self::StaleRevision { .. } => "MATTER_REVISION_STALE",
            Self::OpenerOnly => "MATTER_OPENER_ONLY",
            Self::NotSettleable => "MATTER_NOT_SETTLEABLE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Append all of these or none.
    Commit(Vec<Event>),
    /// The same act was already recorded here. Nothing to append.
    Recorded(Seq),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    Owed,
    /// Settled by this act, which may be a proposal or position.
    Given(Seq),
    Vacant,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub by: Seat,
    pub at: Millis,
    pub replies: BTreeMap<Seat, Reply>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub revision: Revision,
    pub by: Seat,
    pub text: Text,
    pub at: Millis,
    pub positions: BTreeMap<Seat, Stance>,
    /// When the latest position arrived.
    pub moved: Millis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Floor {
    pub asks: BTreeMap<Seq, Ask>,
    pub proposal: Option<Proposal>,
    pub vacant: BTreeSet<Seat>,
    /// Latest act by a seat other than the opener.
    pub last_other: (Seq, Millis),
    withdrawn: Option<Text>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub outcome: Outcome,
    pub at: Millis,
    /// Whose act closed it, so that seat need not be told.
    pub closer: Option<Seat>,
    pub settlement: Option<Text>,
}
/// Only a closed matter has an outcome, and it keeps the floor it closed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Phase {
    Open,
    Closed(Verdict),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matter {
    charter: Charter,
    opened: Millis,
    log: Vec<Event>,
    ids: BTreeMap<ActId, Seq>,
    acts: u32,
    floor: Floor,
    phase: Phase,
}

impl Matter {
    /// The event that starts a matter. Commit it, then [`Matter::replay`] it.
    pub fn open(charter: Charter, text: Text, at: Millis) -> Result<Event, Refusal> {
        if charter.deadline() <= at {
            return Err(Refusal::Overdue);
        }
        Ok(Event::Opened { charter, text, at })
    }

    pub fn replay(events: impl IntoIterator<Item = Event>) -> Result<Self, Corrupt> {
        let mut events = events.into_iter();
        let Some(Event::Opened { charter, text, at }) = events.next() else {
            return Err(Corrupt {
                at: Seq(0),
                reason: "the first event does not open a matter",
            });
        };
        let replies = charter
            .others(Seat::OPENER)
            .map(|s| (s, Reply::Owed))
            .collect();
        let ask = Ask {
            by: Seat::OPENER,
            at,
            replies,
        };
        let mut matter = Self {
            opened: at,
            log: vec![Event::Opened {
                charter: charter.clone(),
                text,
                at,
            }],
            charter,
            ids: BTreeMap::new(),
            acts: 1,
            floor: Floor {
                asks: BTreeMap::from([(Seq(0), ask)]),
                proposal: None,
                vacant: BTreeSet::new(),
                last_other: (Seq(0), at),
                withdrawn: None,
            },
            phase: Phase::Open,
        };
        for event in events {
            matter.apply(event)?;
        }
        if matter.is_open() && matter.reached().is_some() {
            return Err(Corrupt {
                at: Seq(u32::try_from(matter.log.len()).unwrap_or(u32::MAX)),
                reason: "the outcome is missing",
            });
        }
        Ok(matter)
    }

    pub fn charter(&self) -> &Charter {
        &self.charter
    }
    pub fn opened(&self) -> Millis {
        self.opened
    }
    pub fn log(&self) -> &[Event] {
        &self.log
    }
    pub fn acts(&self) -> u32 {
        self.acts
    }
    pub fn asks(&self) -> &BTreeMap<Seq, Ask> {
        &self.floor.asks
    }
    pub fn proposal(&self) -> Option<&Proposal> {
        self.floor.proposal.as_ref()
    }
    pub fn is_vacant(&self, seat: Seat) -> bool {
        self.floor.vacant.contains(&seat)
    }
    pub fn is_open(&self) -> bool {
        matches!(self.phase, Phase::Open)
    }
    pub fn outcome(&self) -> Option<&Outcome> {
        self.verdict().map(|v| &v.outcome)
    }
    pub fn settlement(&self) -> Option<&Text> {
        self.verdict().and_then(|v| v.settlement.as_ref())
    }
    pub(crate) fn verdict(&self) -> Option<&Verdict> {
        match &self.phase {
            Phase::Open => None,
            Phase::Closed(verdict) => Some(verdict),
        }
    }
    pub(crate) fn phase_ref(&self) -> &Phase {
        &self.phase
    }
    pub(crate) fn floor(&self) -> &Floor {
        &self.floor
    }

    /// Record one act. A retry of the same ID returns the original.
    pub fn act(&self, id: ActId, by: Seat, body: Act, now: Millis) -> Result<Decision, Refusal> {
        if let Some(seq) = self.recorded(
            &id,
            |e| matches!(e, Event::Acted { by: b, body: a, .. } if *b == by && *a == body),
        )? {
            return Ok(Decision::Recorded(seq));
        }
        if !self.is_open() {
            return Err(Refusal::Closed);
        }
        if now >= self.charter.deadline() {
            return Err(Refusal::Overdue);
        }
        self.admit(by, &body)?;
        let at = self.time(now);
        Ok(Decision::Commit(self.conclude(vec![Event::Acted {
            id,
            by,
            body,
            at,
        }])))
    }

    /// The opener's decision after a split.
    pub fn settle(
        &self,
        id: ActId,
        by: Seat,
        text: Text,
        now: Millis,
    ) -> Result<Decision, Refusal> {
        if by != Seat::OPENER {
            return Err(Refusal::OpenerOnly);
        }
        if let Some(seq) = self.recorded(
            &id,
            |e| matches!(e, Event::Settled { text: t, .. } if *t == text),
        )? {
            return Ok(Decision::Recorded(seq));
        }
        if !self.unsettled() {
            return Err(Refusal::NotSettleable);
        }
        let at = self.time(now);
        Ok(Decision::Commit(vec![Event::Settled { id, text, at }]))
    }

    /// Events that close an overdue matter. Empty while there is time left.
    pub fn expire(&self, now: Millis) -> Vec<Event> {
        if !self.is_open() || now < self.charter.deadline() {
            return vec![];
        }
        vec![Event::Closed {
            outcome: self.exhausted(Cause::Deadline),
            at: self.time(now),
        }]
    }

    /// Events that record a participant as gone. Empty if there is nothing to record.
    pub fn vacate(&self, seat: Seat, now: Millis) -> Vec<Event> {
        if !self.is_open() || self.is_vacant(seat) || self.charter.party(seat).is_none() {
            return vec![];
        }
        let at = self.time(now);
        self.conclude(vec![Event::Vacated { seat, at }])
    }

    pub(crate) fn unsettled(&self) -> bool {
        self.verdict()
            .is_some_and(|v| matches!(v.outcome, Outcome::Split { .. }) && v.settlement.is_none())
    }

    // A clock that steps backwards must not reorder history.
    fn time(&self, now: Millis) -> Millis {
        self.log.last().map_or(now, |e| e.at().max(now))
    }

    fn recorded(
        &self,
        id: &ActId,
        same: impl FnOnce(&Event) -> bool,
    ) -> Result<Option<Seq>, Refusal> {
        let Some(&seq) = self.ids.get(id) else {
            return Ok(None);
        };
        if self.log.get(seq.0 as usize).is_some_and(same) {
            Ok(Some(seq))
        } else {
            Err(Refusal::ActIdReused)
        }
    }

    fn admit(&self, by: Seat, body: &Act) -> Result<(), Refusal> {
        if self.charter.party(by).is_none() {
            return Err(Refusal::UnknownSeat);
        }
        if self.is_vacant(by) {
            return Err(Refusal::SeatVacant);
        }
        let agreement = self.charter.rule() == Rule::Agreement;
        match body {
            Act::Say { .. } => Ok(()),
            Act::Ask { to, .. } => {
                if to.iter().any(|s| self.charter.party(*s).is_none()) {
                    return Err(Refusal::UnknownSeat);
                }
                if to.is_empty() || to.iter().any(|s| *s == by || self.is_vacant(*s)) {
                    return Err(Refusal::NoAddressee);
                }
                Ok(())
            }
            Act::Answer { ask, .. } => {
                let owed = self.floor.asks.get(ask).and_then(|a| a.replies.get(&by));
                if owed == Some(&Reply::Owed) {
                    Ok(())
                } else {
                    Err(Refusal::NotOwed)
                }
            }
            Act::Propose { .. } | Act::Position { .. } if !agreement => Err(Refusal::RuleForbids),
            Act::Propose { .. } => Ok(()),
            Act::Position { revision, .. } => match &self.floor.proposal {
                None => Err(Refusal::NoProposal),
                Some(p) if p.revision != *revision => Err(Refusal::StaleRevision {
                    current: p.revision,
                }),
                Some(_) => Ok(()),
            },
            Act::Withdraw { .. } if by != Seat::OPENER => Err(Refusal::OpenerOnly),
            Act::Withdraw { .. } => Ok(()),
        }
    }

    // The only place an outcome is decided. Participants never supply one.
    fn conclude(&self, mut events: Vec<Event>) -> Vec<Event> {
        let mut next = self.clone();
        for event in &events {
            next.apply(event.clone())
                .expect("an admitted event applies to the state that admitted it");
        }
        if let Some(outcome) = next.reached() {
            let at = next.time(Millis(0));
            events.push(Event::Closed { outcome, at });
        }
        events
    }

    fn reached(&self) -> Option<Outcome> {
        if let Some(reason) = &self.floor.withdrawn {
            return Some(Outcome::Withdrawn {
                reason: reason.clone(),
            });
        }
        match self.charter.rule() {
            Rule::Acknowledge => {
                let replies = || self.floor.asks.values().flat_map(|a| a.replies.values());
                if self.is_vacant(Seat::OPENER) {
                    return Some(self.exhausted(Cause::SeatLost));
                }
                if replies().all(|r| *r != Reply::Owed) {
                    return Some(if replies().any(|r| *r == Reply::Vacant) {
                        self.exhausted(Cause::SeatLost)
                    } else {
                        Outcome::Acknowledged
                    });
                }
            }
            Rule::Agreement => {
                if !self.floor.vacant.is_empty() {
                    return Some(self.exhausted(Cause::SeatLost));
                }
                if let Some(p) = &self.floor.proposal {
                    let complete = p.positions.len() == self.charter.seats().count();
                    let accepts = p
                        .positions
                        .values()
                        .filter(|s| matches!(s, Stance::Accept))
                        .count();
                    let objected = p
                        .positions
                        .values()
                        .any(|s| matches!(s, Stance::Object { .. }));
                    if complete && !objected && accepts >= 2 {
                        return Some(Outcome::Agreed {
                            revision: p.revision,
                        });
                    }
                }
            }
        }
        (self.acts >= self.charter.max_acts()).then(|| self.exhausted(Cause::ActLimit))
    }

    fn exhausted(&self, cause: Cause) -> Outcome {
        let Some(p) = &self.floor.proposal else {
            return Outcome::Lapsed {
                cause,
                spread: vec![],
            };
        };
        let spread: Vec<_> = self
            .charter
            .seats()
            .map(|(seat, _)| match p.positions.get(&seat) {
                Some(Stance::Accept) => View::Accepted { seat },
                Some(Stance::Object { reason }) => View::Objected {
                    seat,
                    reason: reason.clone(),
                },
                Some(Stance::Abstain { reason }) => View::Abstained {
                    seat,
                    reason: reason.clone(),
                },
                None if self.is_vacant(seat) => View::Vacant { seat },
                None => View::Silent { seat },
            })
            .collect();
        if spread
            .iter()
            .any(|v| matches!(v, View::Objected { .. } | View::Abstained { .. }))
        {
            Outcome::Split {
                revision: p.revision,
                cause,
                spread,
            }
        } else {
            Outcome::Lapsed { cause, spread }
        }
    }

    fn apply(&mut self, event: Event) -> Result<(), Corrupt> {
        let seq = Seq(u32::try_from(self.log.len()).unwrap_or(u32::MAX));
        let corrupt = |reason| Corrupt { at: seq, reason };
        if event.at() < self.time(Millis(0)) {
            return Err(corrupt("time runs backwards"));
        }
        if self.is_open() && !matches!(event, Event::Closed { .. }) && self.reached().is_some() {
            return Err(corrupt("the outcome is missing"));
        }
        match &event {
            Event::Opened { .. } => return Err(corrupt("a matter opens once")),
            Event::Acted { id, by, body, at } => {
                if !self.is_open() {
                    return Err(corrupt("an act follows the outcome"));
                }
                if self.ids.insert(id.clone(), seq).is_some() {
                    return Err(corrupt("an act ID repeats"));
                }
                self.admit(*by, body)
                    .map_err(|_| corrupt("an act breaks the rules"))?;
                self.acts += 1;
                self.floor.fold(seq, *by, body, *at);
            }
            Event::Vacated { seat, .. } => {
                if !self.is_open()
                    || self.charter.party(*seat).is_none()
                    || !self.floor.vacant.insert(*seat)
                {
                    return Err(corrupt("a seat cannot be lost here"));
                }
                for ask in self.floor.asks.values_mut() {
                    if let Some(reply) = ask.replies.get_mut(seat)
                        && *reply == Reply::Owed
                    {
                        *reply = Reply::Vacant;
                    }
                }
            }
            Event::Closed { outcome, at } => {
                if !self.is_open() {
                    return Err(corrupt("a matter closes once"));
                }
                // The log cannot assert an outcome the rules would not reach.
                let reached = self.reached();
                let overdue = *at >= self.charter.deadline();
                let expected = match &reached {
                    Some(outcome) => outcome.clone(),
                    None if overdue => self.exhausted(Cause::Deadline),
                    None => return Err(corrupt("nothing closed this matter")),
                };
                if *outcome != expected {
                    return Err(corrupt("the outcome contradicts the acts"));
                }
                let closer = match self.log.last() {
                    Some(Event::Acted { by, .. }) if reached.is_some() => Some(*by),
                    _ => None,
                };
                self.phase = Phase::Closed(Verdict {
                    outcome: outcome.clone(),
                    at: *at,
                    closer,
                    settlement: None,
                });
            }
            Event::Settled { id, text, .. } => {
                if !self.unsettled() {
                    return Err(corrupt("only an unsettled split can be settled"));
                }
                if self.ids.insert(id.clone(), seq).is_some() {
                    return Err(corrupt("an act ID repeats"));
                }
                if let Phase::Closed(verdict) = &mut self.phase {
                    verdict.settlement = Some(text.clone());
                }
            }
        }
        self.log.push(event);
        Ok(())
    }
}

impl Floor {
    fn fold(&mut self, seq: Seq, by: Seat, body: &Act, at: Millis) {
        if by != Seat::OPENER {
            self.last_other = (seq, at);
        }
        match body {
            Act::Say { .. } => {}
            Act::Ask { to, .. } => {
                let replies = to.iter().map(|s| (*s, Reply::Owed)).collect();
                self.asks.insert(seq, Ask { by, at, replies });
            }
            Act::Answer { ask, .. } => self.reply(*ask, by, seq),
            Act::Propose { text } => {
                let revision = Revision(self.proposal.as_ref().map_or(1, |p| p.revision.0 + 1));
                self.proposal = Some(Proposal {
                    revision,
                    by,
                    text: text.clone(),
                    at,
                    positions: BTreeMap::from([(by, Stance::Accept)]),
                    moved: at,
                });
                self.reply(Seq(0), by, seq);
            }
            Act::Position { position, .. } => {
                if let Some(p) = &mut self.proposal {
                    p.positions.insert(by, position.clone());
                    p.moved = at;
                }
                self.reply(Seq(0), by, seq);
            }
            Act::Withdraw { reason } => self.withdrawn = Some(reason.clone()),
        }
    }

    // Engaging with a proposal answers the opening. Other asks stay owed.
    fn reply(&mut self, ask: Seq, by: Seat, with: Seq) {
        if let Some(reply) = self.asks.get_mut(&ask).and_then(|a| a.replies.get_mut(&by))
            && *reply == Reply::Owed
        {
            *reply = Reply::Given(with);
        }
    }
}
