//! Values that are valid once they exist. Deserializing runs the same checks,
//! so a damaged log cannot smuggle in a value a caller could not construct.
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Invalid(pub &'static str);

/// Milliseconds since the Unix epoch, supplied by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Millis(pub u64);

/// Position of an event in its matter's log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seq(pub u32);

/// Each proposal supersedes the last. A position names the one it judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Revision(pub u32);

/// Index into the charter's seats. Seat 0 opened the matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seat(pub u8);
impl Seat {
    pub const OPENER: Seat = Seat(0);
}

macro_rules! bounded {
    ($(#[$doc:meta])* $name:ident, $max:expr, $error:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);
        impl $name {
            pub const MAX_BYTES: usize = $max;
            pub fn new(value: impl Into<String>) -> Result<Self, Invalid> {
                let value = value.into();
                if value.trim().is_empty() || value.len() > Self::MAX_BYTES {
                    return Err(Invalid($error));
                }
                Ok(Self(value))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl TryFrom<String> for $name {
            type Error = Invalid;
            fn try_from(value: String) -> Result<Self, Invalid> {
                Self::new(value)
            }
        }
        impl From<$name> for String {
            fn from(value: $name) -> String {
                value.0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}
bounded!(
    /// Durable identity of a participant. It outlives any one session.
    Party, 512, "A party needs a durable identity of at most 512 bytes"
);
bounded!(
    /// Caller-chosen identity of one act. Reuse means retry, never repeat.
    ActId, 64, "An act ID must be 1 to 64 bytes"
);
bounded!(
    Text,
    16 * 1024,
    "Text must be 1 byte to 16 KiB and not blank"
);
bounded!(
    Subject,
    200,
    "A subject must be 1 to 200 bytes and not blank"
);

/// How a matter closes on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rule {
    /// Closes once every ask has been answered. Use for "tell that Orc X".
    Acknowledge,
    /// Closes once no seat objects to the same proposal and two accept it.
    Agreement,
}

/// Fixed at opening. Nothing said later can change who decides or how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawCharter", rename_all = "camelCase")]
pub struct Charter {
    subject: Subject,
    rule: Rule,
    seats: Vec<Party>,
    max_acts: u32,
    deadline: Millis,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawCharter {
    subject: Subject,
    rule: Rule,
    seats: Vec<Party>,
    max_acts: u32,
    deadline: Millis,
}
impl TryFrom<RawCharter> for Charter {
    type Error = Invalid;
    fn try_from(r: RawCharter) -> Result<Self, Invalid> {
        Self::new(r.subject, r.rule, r.seats, r.max_acts, r.deadline)
    }
}
impl Charter {
    pub const MAX_SEATS: usize = 8;
    pub const MAX_ACTS: u32 = 200;

    /// The first seat opened the matter.
    pub fn new(
        subject: Subject,
        rule: Rule,
        seats: Vec<Party>,
        max_acts: u32,
        deadline: Millis,
    ) -> Result<Self, Invalid> {
        if !(2..=Self::MAX_SEATS).contains(&seats.len()) {
            return Err(Invalid("A matter needs 2 to 8 seats"));
        }
        if (1..seats.len()).any(|i| seats[..i].contains(&seats[i])) {
            return Err(Invalid("Each participant can hold only one seat"));
        }
        if !(2..=Self::MAX_ACTS).contains(&max_acts) {
            return Err(Invalid("A matter allows 2 to 200 acts"));
        }
        Ok(Self {
            subject,
            rule,
            seats,
            max_acts,
            deadline,
        })
    }
    pub fn subject(&self) -> &Subject {
        &self.subject
    }
    pub fn rule(&self) -> Rule {
        self.rule
    }
    pub fn max_acts(&self) -> u32 {
        self.max_acts
    }
    pub fn deadline(&self) -> Millis {
        self.deadline
    }
    pub fn seats(&self) -> impl Iterator<Item = (Seat, &Party)> {
        (0u8..).map(Seat).zip(&self.seats)
    }
    pub fn party(&self, seat: Seat) -> Option<&Party> {
        self.seats.get(usize::from(seat.0))
    }
    pub fn seat_of(&self, party: &str) -> Option<Seat> {
        self.seats()
            .find_map(|(seat, p)| (p.as_str() == party).then_some(seat))
    }
    pub(crate) fn others(&self, seat: Seat) -> impl Iterator<Item = Seat> {
        self.seats()
            .map(|(s, _)| s)
            .filter(move |other| *other != seat)
    }
}
