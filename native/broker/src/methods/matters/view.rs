//! What the tools return. A sender can always see whether its message arrived.
use super::*;
use crate::{methods::notify::matters::Phase, store::matters::Ended};
use cyberdeck_matter::{Event, Owed, Reply, Rule};

/// Bounds one page of the log. The rest is read with `nextSeq`.
const PAGE: usize = 48 * 1024;

fn at(ms: Millis) -> Value {
    json!(Agents::feed_time(i64::try_from(ms.0).unwrap_or(i64::MAX)))
}
fn owed(o: &Owed) -> Value {
    match o {
        Owed::Reply { ask } => json!({"act":"answer","ask":ask.0}),
        Owed::Position { revision } => {
            json!({"act":"accept, object, abstain or propose","revision":revision.0})
        }
        Owed::Revise { revision } => json!({"act":"propose or ask","revision":revision.0}),
        Owed::Move { .. } => json!({"act":"propose, ask or withdraw"}),
        Owed::Settle => json!({"act":"settle"}),
    }
}

impl Matters {
    pub(super) fn summary(
        &self,
        agents: &Agents,
        id: &str,
        thread: &Thread,
        me: Seat,
    ) -> MethodResult {
        let m = &thread.matter;
        let names = self.names(agents, m)?;
        let all = m.owed();
        let mut out = json!({
            "matterId":id, "subject":m.charter().subject(), "yourSeat":me.0,
            "closesWhen":match m.charter().rule() { Rule::Acknowledge=>"answered", Rule::Agreement=>"agreed" },
            "state":if m.is_open() {"open"} else {"closed"},
            "deadline":at(m.charter().deadline()),
            "actsLeft":m.charter().max_acts().saturating_sub(m.acts()),
            "youOwe":all.iter().filter(|(s,_,_)| *s==me).map(|(_,o,_)| owed(o)).collect::<Vec<_>>(),
            "waitingOn":all.iter().filter(|(s,_,_)| *s!=me)
                .map(|(s,o,_)| json!({"seat":s.0,"name":names[usize::from(s.0)],"for":owed(o)})).collect::<Vec<_>>(),
        });
        if let Some(outcome) = m.outcome() {
            out["outcome"] = json!(outcome);
        }
        if let Some(text) = m.settlement() {
            out["settlement"] = json!(text);
        }
        Ok(out)
    }

    pub(super) fn full(
        &self,
        agents: &Agents,
        id: &str,
        thread: &Thread,
        me: Seat,
        after: u32,
    ) -> MethodResult {
        let m = &thread.matter;
        let mut out = self.summary(agents, id, thread, me)?;
        let names = self.names(agents, m)?;
        let bindings = self.bindings()?;
        let mut seats = vec![];
        for (seat, party) in m.charter().seats() {
            let state = match self.presence(agents, &bindings, party)? {
                _ if m.is_vacant(seat) => "lost",
                Presence::Here(_) => "running",
                Presence::Between(_) | Presence::Away => "away",
                Presence::Gone => "not running",
            };
            seats.push(json!({"seat":seat.0,"name":names[usize::from(seat.0)],"state":state}));
        }
        out["seats"] = json!(seats);
        out["asks"] = m
            .asks()
            .iter()
            .map(|(seq, ask)| {
                let replies: Vec<_> = ask
                    .replies
                    .iter()
                    .map(|(seat, r)| match r {
                        Reply::Owed => json!({"seat":seat.0,"state":"owed"}),
                        Reply::Given(with) => json!({"seat":seat.0,"state":"given","seq":with.0}),
                        Reply::Vacant => json!({"seat":seat.0,"state":"lost"}),
                    })
                    .collect();
                json!({"ask":seq.0,"by":ask.by.0,"replies":replies})
            })
            .collect();
        if let Some(p) = m.proposal() {
            let positions: Vec<_> = p
                .positions
                .iter()
                .map(|(seat, stance)| json!({"seat":seat.0,"position":stance}))
                .collect();
            out["proposal"] =
                json!({"revision":p.revision.0,"by":p.by.0,"text":p.text,"positions":positions});
        }
        let mut deliveries = vec![];
        for d in &thread.deliveries {
            let mut row = json!({"seat":d.seat.0,"for":d.signals});
            match (d.ended, &d.instruction) {
                (Some(Ended::Reached), _) => row["state"] = "delivered".into(),
                (Some(how), _) => row["state"] = how.as_str().into(),
                (None, None) => row["state"] = "sending".into(),
                (None, Some(i)) => {
                    row["state"] = "waiting".into();
                    if let Some(Phase::Waiting {
                        hold: Some(hold), ..
                    }) = self.feed.matter_receipt(i)?.map(|r| r.phase)
                    {
                        row["heldBy"] = hold.into();
                    }
                }
            }
            deliveries.push(row);
        }
        out["deliveries"] = json!(deliveries);
        let (mut log, mut size) = (vec![], 0);
        for (seq, event) in m.log().iter().enumerate().skip(after as usize) {
            let mut row = record(event);
            row["seq"] = json!(seq);
            size += row.to_string().len();
            if !log.is_empty() && size > PAGE {
                out["nextSeq"] = json!(seq);
                break;
            }
            log.push(row);
        }
        out["log"] = json!(log);
        Ok(out)
    }
}

/// The stored event, minus what only the broker needs.
fn record(event: &Event) -> Value {
    let when = at(event.at());
    let mut row = match event {
        Event::Opened { text, .. } => json!({"act":"open","by":0,"text":text}),
        Event::Acted { by, body, .. } => {
            let mut row = json!(body);
            row["by"] = json!(by.0);
            row
        }
        Event::Vacated { seat, .. } => json!({"act":"lost","seat":seat.0}),
        Event::Closed { outcome, .. } => json!({"act":"closed","outcome":outcome}),
        Event::Settled { text, .. } => json!({"act":"settle","by":0,"text":text}),
    };
    row["at"] = when;
    row
}
