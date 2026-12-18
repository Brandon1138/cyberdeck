import { DatabaseSync } from "node:sqlite";

// Receipts and outgoing comments stay on the Mac. A committed request is
// never eligible for another CLI call, even when it has no events yet.
export function openLedger(path) {
  const db = new DatabaseSync(path);
  db.exec(`
    PRAGMA busy_timeout=5000;
    PRAGMA synchronous=FULL;
    PRAGMA foreign_keys=ON;
    CREATE TABLE IF NOT EXISTS requests (
      id TEXT PRIMARY KEY, number INTEGER NOT NULL UNIQUE, node TEXT NOT NULL UNIQUE,
      issue TEXT NOT NULL, command TEXT NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS events (
      id TEXT NOT NULL REFERENCES requests(id), seq INTEGER NOT NULL,
      packet TEXT NOT NULL, final INTEGER NOT NULL, sent INTEGER NOT NULL DEFAULT 0,
      PRIMARY KEY (id, seq)
    ) STRICT;
    CREATE INDEX IF NOT EXISTS outbound ON events(sent);
    CREATE TABLE IF NOT EXISTS pilot_sessions (
      alias TEXT PRIMARY KEY, request TEXT NOT NULL UNIQUE REFERENCES requests(id),
      owner TEXT NOT NULL, plan TEXT NOT NULL, phase TEXT NOT NULL,
      session TEXT UNIQUE, generation INTEGER, approval TEXT
    ) STRICT;
  `);
  const transaction = fn => {
    db.exec("BEGIN IMMEDIATE");
    try {
      const result = fn();
      db.exec("COMMIT");
      return result;
    } catch (error) {
      db.exec("ROLLBACK");
      throw error;
    }
  };
  const entry = db.prepare("SELECT issue,command FROM requests WHERE id=?");
  const history = db.prepare("SELECT packet,final,sent FROM events WHERE id=? ORDER BY seq");
  function get(id) {
    const row = entry.get(id);
    return row ? {
      issue:JSON.parse(row.issue), command:JSON.parse(row.command),
      events:history.all(id).map(e => ({packet:JSON.parse(e.packet),close:!!e.final,sent:!!e.sent})),
    } : null;
  }

  return {
    get,
    register(plan, phase) {
      db.prepare("INSERT INTO pilot_sessions(alias,request,owner,plan,phase) VALUES (?,?,?,?,?)")
        .run(plan.target,plan.id,plan.owner,JSON.stringify(plan),phase);
    },
    session(alias) {
      const row = db.prepare("SELECT * FROM pilot_sessions WHERE alias=?").get(alias);
      if (!row) return null;
      return {...JSON.parse(row.plan),phase:row.phase,sessionId:row.session,generation:row.generation};
    },
    aliases(owner) {
      return db.prepare("SELECT alias FROM pilot_sessions WHERE owner=? ORDER BY rowid DESC")
        .all(owner).map(r=>r.alias);
    },
    latest(target, since) {
      // Do not attribute a historical request for a reused alias to a new pin.
      const row = db.prepare(`SELECT r.id FROM requests r
        WHERE r.rowid >= (SELECT rowid FROM requests WHERE id=?)
        AND json_extract(command,'$.target')=?
        AND json_extract(command,'$.action') IN ('start-worker','start-orc','message')
        ORDER BY r.rowid DESC LIMIT 1`).get(since,target);
      if (!row) return null;
      const packet=get(row.id).events.at(-1)?.packet;
      return {id:row.id,status:packet?.status??"unconfirmed"};
    },
    authorize(id, approval) {
      const r=db.prepare(`UPDATE pilot_sessions SET phase='starting',approval=?
        WHERE request=? AND phase='approval'
        AND NOT EXISTS (SELECT 1 FROM events e WHERE e.id=pilot_sessions.request AND final=1)`)
        .run(JSON.stringify(approval),id);
      if (!r.changes) throw new Error("Missing or previously consumed approval request");
    },
    bind(id, sessionId, generation) {
      const r=db.prepare("UPDATE pilot_sessions SET session=?,generation=?,phase='bound' WHERE request=? AND phase='starting'")
        .run(sessionId,generation,id);
      if (!r.changes) throw new Error("No matching launch receipt");
    },
    reserve(issue,command) {
      return transaction(() => {
        const a = JSON.stringify(issue), b = JSON.stringify(command);
        const row = entry.get(command.id);
        if (row && row.issue === a && row.command === b) return false;
        db.prepare("INSERT INTO requests VALUES(?,?,?,?,?)").run(command.id,issue.number,issue.issueId,a,b);
        return true;
      });
    },
    append(id,status,text,close=false,expectedPhase) {
      return transaction(() => {
        if (expectedPhase && db.prepare("SELECT phase FROM pilot_sessions WHERE request=?").get(id)?.phase!==expectedPhase)
          throw new Error("Request phase changed during review");
        const previous = db.prepare("SELECT packet,final FROM events WHERE id=? ORDER BY seq DESC LIMIT 1").get(id);
        const last = previous && JSON.parse(previous.packet);
        if (last && last.status === status && last.text === text && !!previous.final === close) return last;
        if (previous?.final) throw new Error("Already answered");
        const packet = {id,seq:(last?.seq ?? 0)+1,status,text};
        db.prepare("INSERT INTO events(id,seq,packet,final) VALUES(?,?,?,?)")
          .run(id,packet.seq,JSON.stringify(packet),Number(close));
        if (close && status==="rejected")
          db.prepare("UPDATE pilot_sessions SET phase='rejected' WHERE request=? AND session IS NULL").run(id);
        return packet;
      });
    },
    unfinished() {
      return db.prepare(`SELECT id FROM requests r WHERE NOT EXISTS
        (SELECT 1 FROM events e WHERE e.id=r.id AND e.final=1) ORDER BY r.rowid`).all().map(row => get(row.id));
    },
    pending() {
      return db.prepare(`SELECT issue,packet,final FROM events e JOIN requests USING(id)
        WHERE e.sent=0 ORDER BY e.rowid`).all().map(row =>
        ({issue:JSON.parse(row.issue),packet:JSON.parse(row.packet),close:!!row.final}));
    },
    sent(id,seq) {
      if (!db.prepare("UPDATE events SET sent=1 WHERE id=? AND seq=?").run(id,seq).changes)
        throw new Error("Unknown packet");
    },
    close() { db.close(); },
  };
}
