//! The rules of a *matter*: one bounded conversation between agents that ends
//! with exactly one outcome.
//!
//! This crate decides and folds. It never reads a clock, allocates an ID,
//! touches a disk or sends anything. Callers pass the time in, commit the
//! events that come back, and deliver whatever [`Matter::signals`] reports.
//! State can only be reached by folding events, so what a restarted broker
//! replays is what the running broker had.
mod event;
mod matter;
mod signal;
mod value;

pub use event::{Act, Cause, Event, Outcome, Position, Stance, View};
pub use matter::{Ask, Corrupt, Decision, Matter, Proposal, Refusal, Reply};
pub use signal::{Owed, Signal};
pub use value::{ActId, Charter, Invalid, Millis, Party, Revision, Rule, Seat, Seq, Subject, Text};
