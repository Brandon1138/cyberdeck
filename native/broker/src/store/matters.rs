//! One private SQLite file holds every matter. Each command is one
//! transaction, so a crash leaves all of it or none. The file is created by
//! the first matter, never by startup, and nothing here can stop the broker.
use super::{Result, StoreError, files};
use cyberdeck_matter::{Event, Matter, Seat, Seq};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::BTreeMap,
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

const VERSION: i64 = 1;
const SCHEMA: &str = "
CREATE TABLE matters(id TEXT PRIMARY KEY, request TEXT NOT NULL, created INTEGER NOT NULL,
    live INTEGER NOT NULL DEFAULT 1) STRICT;
CREATE INDEX matters_live ON matters(live) WHERE live = 1;
CREATE TABLE seats(matter TEXT NOT NULL REFERENCES matters(id), seat INTEGER NOT NULL,
    party TEXT NOT NULL, PRIMARY KEY(matter, seat)) STRICT, WITHOUT ROWID;
CREATE INDEX seats_party ON seats(party);
CREATE TABLE events(matter TEXT NOT NULL REFERENCES matters(id), seq INTEGER NOT NULL,
    body TEXT NOT NULL, PRIMARY KEY(matter, seq)) STRICT, WITHOUT ROWID;
CREATE TABLE deliveries(message TEXT PRIMARY KEY, matter TEXT NOT NULL REFERENCES matters(id),
    seat INTEGER NOT NULL, signals TEXT NOT NULL, session TEXT NOT NULL, generation INTEGER NOT NULL,
    body TEXT NOT NULL, instruction TEXT, result TEXT) STRICT;
CREATE INDEX deliveries_matter ON deliveries(matter);
PRAGMA user_version = 1;";

/// How a message ended. Absent while it can still arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Reached,
    Undelivered,
    Cancelled,
    /// The seat moved to another session before this one was read.
    Superseded,
}
impl Ended {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reached => "reached",
            Self::Undelivered => "undelivered",
            Self::Cancelled => "cancelled",
            Self::Superseded => "superseded",
        }
    }
    fn parse(s: &str) -> Result<Self> {
        [
            Self::Reached,
            Self::Undelivered,
            Self::Cancelled,
            Self::Superseded,
        ]
        .into_iter()
        .find(|e| e.as_str() == s)
        .ok_or_else(|| corrupt("unknown delivery result"))
    }
}

/// Written before the message is handed over, with its exact ID and text, so
/// a retry after a crash is the same message and never a second one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub message: String,
    pub seat: Seat,
    pub signals: Vec<String>,
    pub session: String,
    pub generation: u64,
    pub body: String,
    pub instruction: Option<String>,
    pub ended: Option<Ended>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub matter: Matter,
    pub deliveries: Vec<Delivery>,
}

fn corrupt(message: impl Into<String>) -> StoreError {
    StoreError::diagnostic("MATTER_CORRUPT", message, None)
}

pub struct MatterStore {
    path: PathBuf,
    db: Option<Connection>,
    // Only live matters. Any failed write drops its entry, so the next use
    // reads what the disk really holds.
    live: BTreeMap<String, Thread>,
    /// Counts down to a simulated power cut at a write or handover boundary.
    #[cfg(test)]
    pub(crate) crash_in: Option<u32>,
}

impl MatterStore {
    pub fn new(state: &Path) -> Self {
        Self {
            path: state.join("orchestration/matters/matters-v1.sqlite"),
            db: None,
            live: BTreeMap::new(),
            #[cfg(test)]
            crash_in: None,
        }
    }

    /// A place where the process could die. Free outside tests.
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) fn boundary(&mut self) -> Result<()> {
        #[cfg(test)]
        if let Some(n) = &mut self.crash_in {
            if *n == 0 {
                self.live.clear();
                return Err(StoreError::Invalid("TEST_CRASH"));
            }
            *n -= 1;
        }
        Ok(())
    }

    pub fn exists(&self) -> bool {
        self.db.is_some() || self.path.exists()
    }

    fn db(&mut self) -> Result<&mut Connection> {
        if self.db.is_none() {
            files::ensure_private_directory(self.path.parent().expect("matter directory"))?;
            let mut db = Connection::open(&self.path)?;
            fs::set_permissions(&self.path, Permissions::from_mode(0o600))?;
            db.busy_timeout(Duration::from_secs(5))?;
            db.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;
                 PRAGMA checkpoint_fullfsync=ON; PRAGMA foreign_keys=ON;",
            )?;
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            match tx.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? {
                VERSION => {}
                0 => tx.execute_batch(SCHEMA)?,
                _ => return Err(corrupt("matters were written by a newer Cyberdeck")),
            }
            tx.commit()?;
            self.db = Some(db);
        }
        Ok(self.db.as_mut().expect("opened above"))
    }

    pub fn thread(&mut self, id: &str) -> Result<Option<Thread>> {
        if let Some(thread) = self.live.get(id) {
            return Ok(Some(thread.clone()));
        }
        if !self.exists() {
            return Ok(None);
        }
        let Some((thread, live)) = read(self.db()?, id)? else {
            return Ok(None);
        };
        if live {
            self.live.insert(id.into(), thread.clone());
        }
        Ok(Some(thread))
    }

    /// Matters that can still change or still have something to deliver.
    pub fn live(&mut self) -> Result<Vec<String>> {
        if !self.exists() {
            return Ok(vec![]);
        }
        self.ids(
            "SELECT id FROM matters WHERE live = 1 ORDER BY created, id",
            [],
        )
    }

    pub fn of_party(&mut self, party: &str, limit: u32) -> Result<Vec<String>> {
        if !self.exists() {
            return Ok(vec![]);
        }
        self.ids(
            "SELECT m.id FROM matters m JOIN seats s ON s.matter = m.id
             WHERE s.party = ?1 ORDER BY m.live DESC, m.created DESC, m.id LIMIT ?2",
            params![party, limit],
        )
    }

    /// Open matters this party started. Bounds runaway conversations.
    pub fn opened_by(&mut self, party: &str) -> Result<u32> {
        let ids = self.ids(
            "SELECT m.id FROM matters m JOIN seats s ON s.matter = m.id
             WHERE s.party = ?1 AND s.seat = 0 AND m.live = 1",
            [party],
        )?;
        let mut open = 0;
        for id in ids {
            // A damaged matter still counts, but must not block new ones.
            open += u32::from(!matches!(self.thread(&id), Ok(Some(t)) if !t.matter.is_open()));
        }
        Ok(open)
    }

    fn ids(&mut self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<String>> {
        let db = self.db()?;
        let mut query = db.prepare_cached(sql)?;
        let rows = query.query_map(args, |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The request that opened a matter, to tell a retry from a reused ID.
    pub fn request(&mut self, id: &str) -> Result<Option<String>> {
        if !self.exists() {
            return Ok(None);
        }
        Ok(self
            .db()?
            .query_row("SELECT request FROM matters WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn create(&mut self, id: &str, request: &str, opened: &Event) -> Result<Thread> {
        let matter = Matter::replay([opened.clone()]).map_err(|e| corrupt(e.to_string()))?;
        let created = ms(matter.opened().0)?;
        self.write(id, |tx| {
            tx.execute(
                "INSERT INTO matters(id, request, created) VALUES(?1, ?2, ?3)",
                params![id, request, created],
            )?;
            for (seat, party) in matter.charter().seats() {
                tx.execute(
                    "INSERT INTO seats VALUES(?1, ?2, ?3)",
                    params![id, seat.0, party.as_str()],
                )?;
            }
            append(tx, id, 0, std::slice::from_ref(opened))
        })?;
        self.reload(id)
    }

    /// Decide against the stored state and append the result in one step. No
    /// other writer can slip between: the sequence number is the primary key.
    pub fn update<E: From<StoreError>>(
        &mut self,
        id: &str,
        decide: impl FnOnce(&Matter) -> std::result::Result<Vec<Event>, E>,
    ) -> std::result::Result<Option<Thread>, E> {
        let Some(thread) = self.thread(id)? else {
            return Ok(None);
        };
        let events = decide(&thread.matter)?;
        if events.is_empty() {
            return Ok(Some(thread));
        }
        // Prove the log still replays before it becomes durable.
        let next = thread.matter.log().iter().chain(&events).cloned();
        Matter::replay(next).map_err(|e| E::from(corrupt(e.to_string())))?;
        let from = thread.matter.log().len();
        self.write(id, |tx| {
            append(tx, id, from, &events)?;
            // A split can be settled after it was retired. That is news again.
            tx.execute("UPDATE matters SET live = 1 WHERE id = ?1", [id])?;
            Ok(())
        })?;
        Ok(Some(self.reload(id)?))
    }

    pub fn plan(&mut self, id: &str, d: &Delivery) -> Result<()> {
        let signals = serde_json::to_string(&d.signals)?;
        let generation = ms(d.generation)?;
        self.write(id, |tx| {
            tx.execute(
                "INSERT INTO deliveries(message, matter, seat, signals, session, generation, body)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    d.message, id, d.seat.0, signals, d.session, generation, d.body
                ],
            )?;
            Ok(())
        })
    }

    pub fn handed_over(&mut self, id: &str, message: &str, instruction: &str) -> Result<()> {
        self.write(id, |tx| {
            tx.execute(
                "UPDATE deliveries SET instruction = ?2 WHERE message = ?1",
                params![message, instruction],
            )?;
            Ok(())
        })
    }

    /// `session` is where it actually landed, which a renewal can change.
    pub fn ended(&mut self, id: &str, message: &str, how: Ended, session: &str) -> Result<()> {
        self.write(id, |tx| {
            tx.execute(
                "UPDATE deliveries SET result = ?2, session = ?3 WHERE message = ?1",
                params![message, how.as_str(), session],
            )?;
            Ok(())
        })
    }

    /// Nothing is left to change or deliver. The record itself is kept.
    pub fn retire(&mut self, id: &str) -> Result<()> {
        self.write(id, |tx| {
            tx.execute("UPDATE matters SET live = 0 WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    fn write(
        &mut self,
        id: &str,
        work: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        self.boundary()?;
        self.live.remove(id);
        let tx = self
            .db()?
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        work(&tx)?;
        tx.commit()?;
        self.boundary()
    }

    fn reload(&mut self, id: &str) -> Result<Thread> {
        self.thread(id)?
            .ok_or_else(|| corrupt("a committed matter is missing"))
    }
}

fn ms(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| corrupt("a number is out of range"))
}

fn append(tx: &rusqlite::Transaction<'_>, id: &str, from: usize, events: &[Event]) -> Result<()> {
    let mut insert = tx.prepare_cached("INSERT INTO events VALUES(?1, ?2, ?3)")?;
    for (n, event) in events.iter().enumerate() {
        insert.execute(params![
            id,
            ms((from + n) as u64)?,
            serde_json::to_string(event)?
        ])?;
    }
    Ok(())
}

fn read(db: &Connection, id: &str) -> Result<Option<(Thread, bool)>> {
    let live = db
        .query_row("SELECT live FROM matters WHERE id = ?1", [id], |r| {
            r.get::<_, bool>(0)
        })
        .optional()?;
    let Some(live) = live else { return Ok(None) };
    let mut events = vec![];
    let mut query =
        db.prepare_cached("SELECT seq, body FROM events WHERE matter = ?1 ORDER BY seq")?;
    let mut rows = query.query([id])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, u32>(0)? as usize != events.len() {
            return Err(corrupt(format!(
                "matter {id} is missing event {}",
                Seq(events.len() as u32).0
            )));
        }
        let body: String = row.get(1)?;
        events.push(
            serde_json::from_str::<Event>(&body)
                .map_err(|e| corrupt(format!("matter {id}: {e}")))?,
        );
    }
    let matter = Matter::replay(events).map_err(|e| corrupt(format!("matter {id}: {e}")))?;
    let mut query = db.prepare_cached(
        "SELECT message, seat, signals, session, generation, body, instruction, result
         FROM deliveries WHERE matter = ?1 ORDER BY rowid",
    )?;
    let mut rows = query.query([id])?;
    let mut deliveries = vec![];
    while let Some(row) = rows.next()? {
        deliveries.push(Delivery {
            message: row.get(0)?,
            seat: Seat(row.get(1)?),
            signals: serde_json::from_str(&row.get::<_, String>(2)?)
                .map_err(|e| corrupt(format!("matter {id}: {e}")))?,
            session: row.get(3)?,
            generation: u64::try_from(row.get::<_, i64>(4)?)
                .map_err(|_| corrupt("a generation is negative"))?,
            body: row.get(5)?,
            instruction: row.get(6)?,
            ended: row
                .get::<_, Option<String>>(7)?
                .map(|s| Ended::parse(&s))
                .transpose()?,
        });
    }
    Ok(Some((Thread { matter, deliveries }, live)))
}
