//! Reconciliation, not events. Each pass compares what every seat should have
//! been told with what was sent, and closes the gap. A missed wake-up, a crash
//! or a restart only delays a pass, so nothing owed can be lost.
use super::*;
use crate::{
    methods::notify::matters::Phase,
    store::matters::{Delivery, Ended},
};
use cyberdeck_matter::Signal;
use std::time::Duration;

const PERIOD: Duration = Duration::from_secs(5);
/// A session gone this long has lost its seat. Long enough to resume one.
pub(super) const GRACE_MS: u64 = 120_000;
/// Stop trying to tell absent seats how a finished matter ended.
const KEEP_MS: u64 = 7 * 24 * 3_600_000;

#[derive(Default)]
pub(super) struct State {
    pub stopped: bool,
    /// First seen missing. In memory on purpose: a restart starts a new grace
    /// period instead of evicting sessions that are still coming back.
    missing: HashMap<Party, Millis>,
}

/// Call once the feed has recovered, before serving requests.
pub(crate) fn start(service: &Handle, handle: &tokio::runtime::Handle) {
    let weak: Watch = Arc::downgrade(service);
    let kick = service.kick.clone();
    let task = handle.spawn(async move {
        loop {
            let Some(service) = weak.upgrade() else {
                return;
            };
            let busy = writers::spawn(move || service.pass()).await.unwrap_or(true);
            tokio::select! {
                () = kick.notified() => {}
                () = tokio::time::sleep(PERIOD), if busy => {}
            }
        }
    });
    *service.task.lock() = Some(task);
}

impl Matters {
    /// One reconciliation pass. Returns whether another is worth scheduling.
    pub(super) fn pass(&self) -> bool {
        let mut state = self.pump.lock();
        if state.stopped {
            return false;
        }
        let result = (|| {
            let live = self.store.lock().live().map_err(store_error)?;
            if live.is_empty() {
                state.missing.clear();
                return Ok(false);
            }
            let agents = self.agents();
            let bindings = self.bindings()?;
            for id in &live {
                // One damaged or stuck matter must not starve the rest.
                if let Err(e) = self.advance(&agents, &bindings, &mut state, id) {
                    tracing::warn!(code = %e.code, matter = %id, "Matter held");
                    #[cfg(test)]
                    if e.code == "TEST_CRASH" {
                        return Err(e);
                    }
                }
            }
            Ok::<_, RpcError>(true)
        })();
        result.unwrap_or_else(|e| {
            tracing::warn!(code = %e.code, "Matter delivery held");
            true
        })
    }

    fn advance(
        &self,
        agents: &Agents,
        bindings: &HashMap<String, Value>,
        state: &mut State,
        id: &str,
    ) -> Result<()> {
        let now = (self.clock)();
        let thread = self.thread(id)?;

        // Who is where, and who has been gone too long to wait for.
        let mut here = HashMap::new();
        let mut gone = Occupied::new();
        for (seat, party) in thread.matter.charter().seats() {
            match self.presence(agents, bindings, party)? {
                Presence::Here(address) => {
                    state.missing.remove(party);
                    here.insert(seat, address);
                }
                Presence::Between(_) | Presence::Away => {
                    state.missing.remove(party);
                }
                Presence::Gone => {
                    let since = *state.missing.entry(party.clone()).or_insert(now);
                    if now.0.saturating_sub(since.0) >= GRACE_MS {
                        gone.insert(seat);
                    }
                }
            }
        }
        for seat in &gone {
            self.change(id, |m| m.vacate(*seat, now))?;
        }
        let thread = self.change(id, |m| m.expire(now))?;

        let signals = thread.matter.signals(now);
        for d in thread.deliveries.iter().filter(|d| d.ended.is_none()) {
            self.follow(id, d, here.get(&d.seat), &signals)?;
        }
        let thread = self.thread(id)?;

        // One message per seat, however many things it now needs to know.
        let mut waiting = false;
        let names = self.names(agents, &thread.matter)?;
        for (seat, _) in thread.matter.charter().seats() {
            let news: Vec<_> = signals
                .iter()
                .filter(|(s, signal)| {
                    *s == seat && !told(&thread.deliveries, seat, *signal, here.get(&seat))
                })
                .map(|(_, signal)| *signal)
                .collect();
            if news.is_empty() || gone.contains(&seat) {
                continue;
            }
            let Some(address) = here.get(&seat) else {
                waiting = true;
                continue;
            };
            let keys: Vec<_> = news.iter().map(ToString::to_string).collect();
            let attempt = thread.deliveries.iter().filter(|d| d.seat == seat).count();
            let delivery = Delivery {
                message: uuid(&format!("matter-message\0{id}\0{}\0{attempt}", seat.0)),
                seat,
                body: text::message(id, &thread.matter, seat, &news, &names),
                signals: keys,
                session: address.session.clone(),
                generation: address.generation,
                instruction: None,
                ended: None,
            };
            self.store.lock().plan(id, &delivery).map_err(store_error)?;
            self.hand_over(id, &delivery, address)?;
        }

        let thread = self.thread(id)?;
        let finished = !thread.matter.is_open()
            && !waiting
            && thread.deliveries.iter().all(|d| d.ended.is_some())
            && self.quiet(&thread.matter, now);
        let expired = thread
            .matter
            .log()
            .last()
            .is_some_and(|e| now.0.saturating_sub(e.at().0) >= KEEP_MS);
        if finished || !thread.matter.is_open() && expired {
            self.store.lock().retire(id).map_err(store_error)?;
        }
        Ok(())
    }

    fn change(
        &self,
        id: &str,
        decide: impl FnOnce(&Matter) -> Vec<cyberdeck_matter::Event>,
    ) -> Result<Thread> {
        self.store
            .lock()
            .update(id, |m| Ok::<_, Failure>(decide(m)))
            .map_err(|Failure(e)| e)?
            .ok_or_else(|| not_found(id))
    }

    /// Whether time alone can no longer produce another message.
    fn quiet(&self, matter: &Matter, now: Millis) -> bool {
        matter.owed().is_empty()
            || matter
                .signals(now)
                .iter()
                .any(|(_, s)| matches!(s, Signal::Reminder(_)))
    }

    /// Send, or resend after a crash, exactly the recorded message.
    fn hand_over(&self, id: &str, d: &Delivery, to: &Address) -> Result<()> {
        // The recorded session wins: a retry must not become a new address.
        let to = Address {
            session: d.session.clone(),
            ..to.clone()
        };
        let receipt = self.feed.matter_send(&to, &d.message, &d.body)?;
        self.store.lock().boundary().map_err(store_error)?;
        self.store
            .lock()
            .handed_over(id, &d.message, &receipt.instruction)
            .map_err(store_error)
    }

    /// Bring one unfinished delivery up to date with the instruction queue.
    fn follow(
        &self,
        id: &str,
        d: &Delivery,
        here: Option<&Address>,
        signals: &[(Seat, Signal)],
    ) -> Result<()> {
        let current = d.signals.iter().any(|key| {
            signals
                .iter()
                .any(|(seat, s)| *seat == d.seat && s.to_string() == *key)
        });
        let moved = here.is_some_and(|a| a.session != d.session);
        let end = |how, session: &str| {
            self.store
                .lock()
                .ended(id, &d.message, how, session)
                .map_err(store_error)
        };
        let instruction = &match &d.instruction {
            Some(instruction) => instruction.clone(),
            // Planned but maybe never sent, and no longer true. Sending could
            // type it at once, so only withdraw what the queue already holds.
            None if !current => {
                let Some(sent) = self.feed.matter_find(&d.message)? else {
                    return end(Ended::Cancelled, &d.session);
                };
                self.store
                    .lock()
                    .handed_over(id, &d.message, &sent.instruction)
                    .map_err(store_error)?;
                sent.instruction
            }
            None => {
                return match here {
                    // Planned but maybe never sent. A repeat is the same message.
                    Some(address) if !moved || address.resident => self.hand_over(id, d, address),
                    Some(_) => end(Ended::Superseded, &d.session),
                    None => Ok(()),
                };
            }
        };
        let Some(mut receipt) = self.feed.matter_receipt(instruction)? else {
            return end(Ended::Undelivered, &d.session);
        };
        if let Phase::Waiting { movable, .. } = receipt.phase {
            // A renewed resident inherits what its predecessor never saw.
            let inherits = here.is_some_and(|a| a.resident) && movable;
            let stranded = moved && receipt.session == d.session && !inherits;
            if !current || stranded {
                self.feed.matter_cancel(instruction)?;
                receipt = self.feed.matter_receipt(instruction)?.unwrap_or(receipt);
            }
            if stranded && matches!(receipt.phase, Phase::Waiting { .. }) {
                return end(Ended::Superseded, &receipt.session);
            }
        }
        match receipt.phase {
            Phase::Waiting { .. } => Ok(()),
            Phase::Reached => end(Ended::Reached, &receipt.session),
            Phase::Undelivered => end(Ended::Undelivered, &receipt.session),
            Phase::Cancelled => end(Ended::Cancelled, &receipt.session),
        }
    }
}

/// Whether this seat already has, or is about to get, this signal.
fn told(sent: &[Delivery], seat: Seat, signal: Signal, here: Option<&Address>) -> bool {
    let key = signal.to_string();
    sent.iter()
        .filter(|d| d.seat == seat && d.signals.contains(&key))
        .any(|d| {
            let same = here.is_none_or(|a| a.session == d.session);
            match d.ended {
                None => true,
                // Whoever holds the seat now must know what it owes. News
                // that a predecessor already read is not repeated.
                Some(Ended::Reached | Ended::Cancelled) => {
                    same || !matches!(signal, Signal::Owed(_) | Signal::Reminder(_))
                }
                Some(Ended::Undelivered) => {
                    same && here.is_none_or(|a| a.generation == d.generation)
                }
                Some(Ended::Superseded) => false,
            }
        })
}
