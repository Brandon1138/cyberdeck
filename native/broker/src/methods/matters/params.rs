//! Strict request shapes. Unknown or contradictory fields are refused rather
//! than ignored, because an ignored field is an instruction silently dropped.
use super::Result;
use crate::protocol::RpcError;
use cyberdeck_matter::{
    Act as Body, Charter, Matter, Revision, Rule, Seat, Seq, Stance, Subject, Text,
};
use serde::Deserialize;

pub(super) fn parse<'a, T: Deserialize<'a>>(raw: &'a str) -> Result<T> {
    serde_json::from_str(raw).map_err(|e| RpcError::new("INVALID_REQUEST", e.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum ClosesWhen {
    Answered,
    Agreed,
}
impl From<ClosesWhen> for Rule {
    fn from(v: ClosesWhen) -> Rule {
        match v {
            ClosesWhen::Answered => Rule::Acknowledge,
            ClosesWhen::Agreed => Rule::Agreement,
        }
    }
}

fn four_hours() -> u32 {
    240
}
fn forty() -> u32 {
    40
}
fn minutes<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<u32, D::Error> {
    let n = u32::deserialize(d)?;
    if (5..=7 * 24 * 60).contains(&n) {
        Ok(n)
    } else {
        Err(serde::de::Error::custom(
            "deadlineMinutes must be 5 to 10080",
        ))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Open {
    pub actor_session_id: String,
    pub request_id: String,
    pub to: Vec<String>,
    pub subject: Subject,
    pub text: Text,
    pub closes_when: ClosesWhen,
    #[serde(default = "four_hours", deserialize_with = "minutes")]
    pub deadline_minutes: u32,
    #[serde(default = "forty")]
    pub max_acts: u32,
}
impl Open {
    /// What a retry must repeat exactly. The caller's own session is left out
    /// so that a renewed Strigoi can finish a call its predecessor started.
    pub fn fingerprint(&self) -> String {
        serde_json::json!([
            self.to,
            self.subject,
            self.text,
            Rule::from(self.closes_when),
            self.deadline_minutes,
            self.max_acts.min(Charter::MAX_ACTS + 1)
        ])
        .to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Kind {
    Say,
    Ask,
    Answer,
    Propose,
    Accept,
    Object,
    Abstain,
    Withdraw,
    Settle,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Post {
    pub actor_session_id: String,
    pub matter_id: String,
    pub request_id: String,
    pub act: Kind,
    pub text: Option<Text>,
    pub to: Option<Vec<u8>>,
    pub ask: Option<u32>,
    pub revision: Option<u32>,
}

pub(super) enum Act {
    Act(Body),
    Settle(Text),
}

impl Post {
    pub fn act(&self, matter: &Matter, me: Seat) -> Result<Act> {
        let wrong = |m: &str| RpcError::new("INVALID_REQUEST", m.to_owned());
        let only = |used: [bool; 3]| {
            let given = [
                self.to.is_some(),
                self.ask.is_some(),
                self.revision.is_some(),
            ];
            if (0..3).any(|n| given[n] && !used[n]) {
                return Err(wrong(
                    "to belongs to ask, ask to answer, and revision to accept, object and abstain",
                ));
            }
            Ok(())
        };
        only([
            self.act == Kind::Ask,
            self.act == Kind::Answer,
            matches!(self.act, Kind::Accept | Kind::Object | Kind::Abstain),
        ])?;
        let text = || {
            self.text
                .clone()
                .ok_or_else(|| wrong("This act needs text"))
        };
        let position = |position| {
            let revision = self
                .revision
                .ok_or_else(|| wrong("Name the revision you read"))?;
            Ok(Act::Act(Body::Position {
                revision: Revision(revision),
                position,
            }))
        };
        Ok(Act::Act(match self.act {
            Kind::Say => Body::Say { text: text()? },
            Kind::Ask => {
                let to = match &self.to {
                    Some(to) => to.iter().copied().map(Seat).collect(),
                    None => matter
                        .charter()
                        .seats()
                        .map(|(s, _)| s)
                        .filter(|s| *s != me && !matter.is_vacant(*s))
                        .collect(),
                };
                Body::Ask { to, text: text()? }
            }
            Kind::Answer => Body::Answer {
                // The opening is ask 0, the usual thing to answer.
                ask: Seq(self.ask.unwrap_or(0)),
                text: text()?,
            },
            Kind::Propose => Body::Propose { text: text()? },
            Kind::Accept if self.text.is_some() => {
                return Err(wrong(
                    "An acceptance is unconditional and takes no text. Object, or propose your own revision",
                ));
            }
            Kind::Accept => return position(Stance::Accept),
            Kind::Object => return position(Stance::Object { reason: text()? }),
            Kind::Abstain => return position(Stance::Abstain { reason: text()? }),
            Kind::Withdraw => Body::Withdraw { reason: text()? },
            Kind::Settle => return Ok(Act::Settle(text()?)),
        }))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Read {
    pub actor_session_id: String,
    pub matter_id: Option<String>,
    #[serde(default)]
    pub after_seq: u32,
}
