//! Matters between orchestrators: `agent.matter.open`, `.post` and `.read`.
//!
//! The rules live in the `cyberdeck-matter` crate. This module supplies what
//! rules cannot: who is calling, what time it is, where each seat runs now,
//! and getting owed messages there. See docs/architecture/matters.md.
mod params;
mod pump;
mod text;
mod view;

#[cfg(test)]
mod tests;

use crate::{
    methods::notify::{Feed, matters::Address},
    projection::{agents::AgentsView as Agents, shared::Shared},
    protocol::{MethodResult, RpcError},
    server::{MethodRegistry, writers},
    store::{
        StoreError,
        matters::{MatterStore, Thread},
    },
};
use cyberdeck_matter::{ActId, Charter, Decision, Invalid, Matter, Millis, Party, Refusal, Seat};
use params::{Act, Open, Post, Read};
use parking_lot::Mutex;
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Weak},
};

pub(crate) use pump::start;

type Result<T> = std::result::Result<T, RpcError>;
type Clock = Arc<dyn Fn() -> Millis + Send + Sync>;

const RESIDENT: &str = "resident:strigoi";
/// Bounds one runaway conversation spawning others.
const MAX_OPEN: u32 = 20;

fn str(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn store_error(e: StoreError) -> RpcError {
    RpcError::new(e.code(), e.to_string())
}
fn refused(e: Refusal) -> RpcError {
    RpcError::new(e.code(), e.to_string())
}
fn invalid(e: Invalid) -> RpcError {
    RpcError::new("INVALID_REQUEST", e.to_string())
}
struct Failure(RpcError);
impl From<StoreError> for Failure {
    fn from(e: StoreError) -> Self {
        Self(store_error(e))
    }
}
impl From<Refusal> for Failure {
    fn from(e: Refusal) -> Self {
        Self(refused(e))
    }
}

pub(crate) struct Matters {
    shared: Arc<Shared>,
    feed: Arc<Feed>,
    store: Mutex<MatterStore>,
    clock: Clock,
    kick: Arc<tokio::sync::Notify>,
    pump: Mutex<pump::State>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

pub(crate) fn register(registry: &mut MethodRegistry, shared: Arc<Shared>, feed: Arc<Feed>) {
    let clock: Clock = Arc::new(|| {
        let ms = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
        Millis(u64::try_from(ms).unwrap_or_default() + skipped())
    });
    let service = Arc::new(Matters::new(shared, feed, clock));
    for name in [
        "agent.matter.open",
        "agent.matter.post",
        "agent.matter.read",
    ] {
        let service = service.clone();
        registry.register(name, move |_, params: Box<RawValue>| {
            let service = service.clone();
            async move {
                writers::spawn(move || service.call(name, params.get()))
                    .await
                    .map_err(|e| RpcError::new("INTERNAL_ERROR", e.to_string()))?
            }
        });
    }
    registry.matters = Some(service);
}

/// Lets the acceptance script pass hours in seconds. Not in release builds.
#[cfg(debug_assertions)]
fn skipped() -> u64 {
    std::env::var_os("CYBERDECK_TEST_MATTER_CLOCK")
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|ms| ms.trim().parse().ok())
        .unwrap_or_default()
}
#[cfg(not(debug_assertions))]
fn skipped() -> u64 {
    0
}

/// Where a seat is right now.
enum Presence {
    Here(Address),
    /// Strigoi between sessions, with the directory it will run in.
    Between(Value),
    /// Strigoi switched off. It keeps its seat.
    Away,
    Gone,
}

impl Matters {
    fn new(shared: Arc<Shared>, feed: Arc<Feed>, clock: Clock) -> Self {
        Self {
            store: Mutex::new(MatterStore::new(&shared.ctx.state_dir)),
            shared,
            feed,
            clock,
            kick: Arc::default(),
            pump: Mutex::default(),
            task: Mutex::default(),
        }
    }

    fn call(&self, method: &str, raw: &str) -> MethodResult {
        match method {
            "agent.matter.open" => self.open(&params::parse(raw)?),
            "agent.matter.post" => self.post(&params::parse(raw)?),
            _ => self.read(&params::parse(raw)?),
        }
    }

    fn agents(&self) -> Agents {
        Agents::new(self.shared.clone())
    }

    /// The caller's durable identity, by the one existing derivation.
    fn caller(&self, agents: &Agents, actor: &str, write: bool) -> Result<(Value, Party)> {
        let binding = match agents.feed_binding(actor, write)? {
            Some(binding) => binding,
            None => agents.feed_wait_binding(actor)?,
        };
        let party = Party::new(Agents::feed_controller(&binding)).map_err(invalid)?;
        Ok((binding, party))
    }

    /// Hold the resident's admission permit and the binding authority for the
    /// whole decision, so neither identity nor grant can change under it.
    fn acting<T>(&self, actor: &str, work: impl FnOnce(&Agents) -> Result<T>) -> Result<T> {
        self.feed.admitted(actor, || {
            let gate = crate::store::attention::authority(&self.shared.ctx.state_dir)
                .map_err(store_error)?;
            let _held = gate.lock();
            work(&self.agents())
        })
    }

    fn resident(&self) -> Result<Party> {
        let key = json!({"key":RESIDENT,"kind":"resident","scope":{"kind":"fleet"}});
        Party::new(Agents::feed_controller(&key)).map_err(invalid)
    }

    fn presence(
        &self,
        agents: &Agents,
        bindings: &HashMap<String, Value>,
        party: &Party,
    ) -> Result<Presence> {
        if *party == self.resident()? {
            let state = self
                .shared
                .bindings
                .lock()
                .resident_state()
                .map_err(store_error)?;
            let session = str(&state["activeBinding"]["sessionId"]);
            return Ok(if state["desired"] != "enabled" {
                Presence::Away
            } else if session.is_empty() {
                match &state["selection"]["cwd"] {
                    Value::Null => Presence::Away,
                    cwd => Presence::Between(cwd.clone()),
                }
            } else {
                Presence::Here(Address {
                    session: session.into(),
                    generation: state["activeGeneration"].as_u64().unwrap_or(1),
                    resident: true,
                })
            });
        }
        let Some(binding) = bindings.get(party.as_str()) else {
            return Ok(Presence::Gone);
        };
        let id = str(&binding["sessionId"]);
        let row = match agents.feed_session(id) {
            Ok(row) => row,
            Err(e) if e.code == "SESSION_NOT_FOUND" => return Ok(Presence::Gone),
            // An unreadable catalog says nothing about who is running.
            Err(e) => return Err(e),
        };
        // An interrupted session keeps its queue until someone resumes it.
        let interrupted =
            row["executionState"] == "cancelled" && row["attentionState"] == "interrupted";
        let running = matches!(str(&row["executionState"]), "starting" | "active")
            && row["exitCode"].is_null();
        Ok(if running || interrupted {
            Presence::Here(Address {
                session: id.into(),
                generation: row["generation"].as_u64().unwrap_or(1),
                resident: false,
            })
        } else {
            Presence::Gone
        })
    }

    fn bindings(&self) -> Result<HashMap<String, Value>> {
        Ok(self
            .shared
            .bindings
            .lock()
            .list()
            .map_err(store_error)?
            .into_iter()
            .map(|b| (Agents::feed_controller(&b), b))
            .collect())
    }

    /// Turn an address an agent can see into the identity behind it.
    fn invite(&self, agents: &Agents, opener: &Value, to: &str) -> Result<Party> {
        let resident = self.resident()?;
        let bindings = self.bindings()?;
        let party = if to == "strigoi" {
            resident
        } else {
            let binding = self
                .shared
                .bindings
                .lock()
                .find_by_session_id(to)
                .map_err(store_error)?;
            let Some(binding) = binding else {
                return Err(RpcError::new(
                    "MATTER_PARTICIPANT_UNKNOWN",
                    format!(
                        "{to} is not a bound orchestrator. Address an Orc by its session ID, or Strigoi as \"strigoi\". Workers cannot hold a seat; use cyberdeck_thread_message for them"
                    ),
                ));
            };
            Party::new(Agents::feed_controller(&binding)).map_err(invalid)?
        };
        let (session, cwd) = match self.presence(agents, &bindings, &party)? {
            Presence::Here(address) => {
                let cwd = agents.feed_session(&address.session)?["cwd"].clone();
                (Some(address.session), cwd)
            }
            // Strigoi outlives its sessions. While it starts or renews, the
            // matter opens and its message waits for the next one.
            Presence::Between(cwd) => (None, cwd),
            Presence::Away | Presence::Gone => {
                return Err(RpcError::new(
                    "MATTER_PARTICIPANT_UNAVAILABLE",
                    format!("{to} is not running, so nothing was sent"),
                ));
            }
        };
        if !Agents::feed_allows(opener, "workflow.run", session.as_deref(), &cwd) {
            return Err(RpcError::new(
                "CAPABILITY_DENIED",
                format!("{to} is outside this orchestrator's workflow.run grant"),
            ));
        }
        Ok(party)
    }

    fn open(&self, p: &Open) -> MethodResult {
        let view = self.acting(&p.actor_session_id, |agents| {
            let (binding, me) = self.caller(agents, &p.actor_session_id, true)?;
            ActId::new(p.request_id.clone()).map_err(invalid)?;
            let id = matter_id(&me, &p.request_id);
            let request = hex::encode(Sha256::digest(p.fingerprint()));
            let prior = self.store.lock().request(&id).map_err(store_error)?;
            if let Some(prior) = prior {
                if prior != request {
                    return Err(RpcError::new(
                        "MATTER_REQUEST_ID_REUSED",
                        "That requestId already opened a different matter. Use a new one",
                    ));
                }
                return self.show(agents, &id, &me);
            }
            let mut seats = vec![me.clone()];
            for to in &p.to {
                seats.push(self.invite(agents, &binding, to)?);
            }
            let now = (self.clock)();
            let deadline = Millis(now.0 + u64::from(p.deadline_minutes) * 60_000);
            let charter = Charter::new(
                p.subject.clone(),
                p.closes_when.into(),
                seats,
                p.max_acts,
                deadline,
            )
            .map_err(invalid)?;
            let opened = Matter::open(charter, p.text.clone(), now).map_err(refused)?;
            {
                let mut store = self.store.lock();
                if store.opened_by(me.as_str()).map_err(store_error)? >= MAX_OPEN {
                    return Err(RpcError::new(
                        "MATTER_LIMIT",
                        format!("This orchestrator already has {MAX_OPEN} unfinished matters. Finish or withdraw one first"),
                    ));
                }
                store.create(&id, &request, &opened).map_err(store_error)?;
            }
            self.show(agents, &id, &me)
        });
        // Even a failed call may have committed before it failed.
        self.kick.notify_one();
        view
    }

    fn post(&self, p: &Post) -> MethodResult {
        let view = self.acting(&p.actor_session_id, |agents| {
            let (_, me) = self.caller(agents, &p.actor_session_id, true)?;
            // Each seat has its own ID space, so two agents can both use "1".
            let decided = self.store.lock().update(&p.matter_id, |matter| {
                let seat = seat(matter, &me).map_err(Failure)?;
                ActId::new(p.request_id.clone()).map_err(|e| Failure(invalid(e)))?;
                let id = ActId::new(format!("{}:{}", seat.0, short(&p.request_id)))
                    .map_err(|e| Failure(invalid(e)))?;
                let now = (self.clock)();
                let decision = match p.act(matter, seat).map_err(Failure)? {
                    Act::Settle(text) => matter.settle(id, seat, text, now)?,
                    Act::Act(act) => matter.act(id, seat, act, now)?,
                };
                Ok::<_, Failure>(match decision {
                    Decision::Commit(events) => events,
                    Decision::Recorded(_) => vec![],
                })
            });
            match decided {
                Ok(Some(_)) => self.show(agents, &p.matter_id, &me),
                Ok(None) => Err(not_found(&p.matter_id)),
                Err(Failure(e)) => Err(e),
            }
        });
        self.kick.notify_one();
        view
    }

    fn read(&self, p: &Read) -> MethodResult {
        let agents = self.agents();
        let (_, me) = self.caller(&agents, &p.actor_session_id, false)?;
        if let Some(id) = &p.matter_id {
            let thread = self.thread(id)?;
            let seat = seat(&thread.matter, &me)?;
            return self.full(&agents, id, &thread, seat, p.after_seq);
        }
        let ids = self
            .store
            .lock()
            .of_party(me.as_str(), 30)
            .map_err(store_error)?;
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            rows.push(match self.show(&agents, &id, &me) {
                Ok(row) => row,
                // One damaged matter must not hide the others.
                Err(e) => json!({"matterId":id,"error":{"code":e.code,"message":e.message}}),
            });
        }
        Ok(json!({"matters":rows}))
    }

    fn thread(&self, id: &str) -> Result<Thread> {
        self.store
            .lock()
            .thread(id)
            .map_err(store_error)?
            .ok_or_else(|| not_found(id))
    }

    fn show(&self, agents: &Agents, id: &str, me: &Party) -> MethodResult {
        let thread = self.thread(id)?;
        let seat = seat(&thread.matter, me)?;
        self.summary(agents, id, &thread, seat)
    }

    /// How people see each seat: a session name, or Strigoi.
    fn names(&self, agents: &Agents, matter: &Matter) -> Result<Vec<String>> {
        let resident = self.resident()?;
        let bindings = self.bindings()?;
        let mut names: Vec<String> = matter
            .charter()
            .seats()
            .map(|(seat, party)| {
                if *party == resident {
                    return "Strigoi".into();
                }
                bindings
                    .get(party.as_str())
                    .and_then(|b| agents.feed_session(str(&b["sessionId"])).ok())
                    .and_then(|row| row["name"].as_str())
                    .filter(|name| !name.trim().is_empty())
                    .map_or_else(
                        || format!("Orc in seat {}", seat.0),
                        |name| name.chars().take(80).collect(),
                    )
            })
            .collect();
        // Unnamed sessions share a default title. Never leave two alike.
        let alike: Vec<_> = names
            .iter()
            .map(|n| names.iter().filter(|m| *m == n).count() > 1)
            .collect();
        for (seat, name) in names.iter_mut().enumerate().filter(|(n, _)| alike[*n]) {
            *name = format!("{name}, seat {seat}");
        }
        Ok(names)
    }

    /// Finish the pass in flight, then never start another.
    pub(crate) fn stop(&self) {
        if let Some(task) = self.task.lock().take() {
            task.abort();
        }
        self.pump.lock().stopped = true;
    }
}

// One answer for "missing" and "not yours", so an ID reveals nothing.
fn not_found(id: &str) -> RpcError {
    RpcError::new(
        "MATTER_NOT_FOUND",
        format!("No matter {id} includes this orchestrator"),
    )
}
fn seat(matter: &Matter, me: &Party) -> Result<Seat> {
    matter.charter().seat_of(me.as_str()).ok_or_else(|| {
        RpcError::new(
            "MATTER_NOT_FOUND",
            "No such matter includes this orchestrator",
        )
    })
}

fn uuid(seed: &str) -> String {
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&Sha256::digest(seed)[..16]);
    bytes[6] = 0x40 | (bytes[6] & 0xf);
    bytes[8] = 0x80 | (bytes[8] & 0x3f);
    uuid::Uuid::from_bytes(bytes).to_string()
}
fn matter_id(opener: &Party, request: &str) -> String {
    uuid(&format!("matter\0{opener}\0{request}"))
}
/// Fits any accepted request ID behind a seat prefix without collisions.
fn short(request: &str) -> String {
    hex::encode(&Sha256::digest(request)[..24])
}

pub(crate) type Handle = Arc<Matters>;
type Watch = Weak<Matters>;
type Occupied = BTreeSet<Seat>;
