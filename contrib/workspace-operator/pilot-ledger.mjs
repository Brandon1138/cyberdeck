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
    CREATE TABLE IF NOT EXISTS reply_checks (
      id TEXT PRIMARY KEY REFERENCES requests(id),
      ready_at INTEGER NOT NULL,
      consumed INTEGER NOT NULL DEFAULT 0
    ) STRICT;
    CREATE TABLE IF NOT EXISTS pilot_sessions (
      alias TEXT PRIMARY KEY, request TEXT NOT NULL UNIQUE REFERENCES requests(id),
      owner TEXT NOT NULL, plan TEXT NOT NULL, phase TEXT NOT NULL,
      session TEXT UNIQUE, generation INTEGER, approval TEXT
    ) STRICT;
    CREATE TABLE IF NOT EXISTS maintenance (
      request TEXT PRIMARY KEY REFERENCES requests(id),
      plan TEXT NOT NULL, phase TEXT NOT NULL, approval TEXT
    ) STRICT;
    CREATE TABLE IF NOT EXISTS intake_receipts (
      issue_number INTEGER NOT NULL,
      issue_id TEXT NOT NULL,
      request_id TEXT,
      last_proven_step TEXT,
      outcome TEXT,
      reason TEXT,
      broker_id TEXT,
      message_id TEXT,
      dispatch_state TEXT NOT NULL DEFAULT 'none',
      updated_at INTEGER NOT NULL,
      PRIMARY KEY (issue_number, issue_id)
    ) STRICT;
    CREATE TABLE IF NOT EXISTS intake_log (
      seq INTEGER PRIMARY KEY AUTOINCREMENT,
      issue_number INTEGER NOT NULL,
      issue_id TEXT,
      request_id TEXT,
      outcome TEXT NOT NULL,
      last_proven_step TEXT,
      reason TEXT NOT NULL,
      broker_id TEXT,
      message_id TEXT,
      recorded_at INTEGER NOT NULL
    ) STRICT;
  `);
  const stepRank = { accepted: 1, launched: 2, queued: 3, consumed: 4, replied: 5 };
  const mergeStep = (current, next) => {
    if (!next) return current ?? null;
    if (!current) return next;
    return (stepRank[next] ?? 0) >= (stepRank[current] ?? 0) ? next : current;
  };
  const formatReceipt = row => row ? {
    issueNumber: row.issue_number,
    issueId: row.issue_id,
    requestId: row.request_id,
    lastProvenStep: row.last_proven_step,
    outcome: row.outcome,
    reason: row.reason,
    brokerId: row.broker_id,
    messageId: row.message_id,
    dispatchState: row.dispatch_state,
    updatedAt: row.updated_at,
  } : null;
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
  const entryByIssue = db.prepare("SELECT id,issue,command FROM requests WHERE number=? AND node=?");
  const history = db.prepare("SELECT packet,final,sent FROM events WHERE id=? ORDER BY seq");
  const selectReceipt = db.prepare("SELECT * FROM intake_receipts WHERE issue_number=? AND issue_id=?");
  const selectReceiptByRequest = db.prepare("SELECT * FROM intake_receipts WHERE request_id=? ORDER BY updated_at DESC LIMIT 1");
  function get(id) {
    const row = entry.get(id);
    return row ? {
      issue:JSON.parse(row.issue), command:JSON.parse(row.command),
      events:history.all(id).map(e => ({packet:JSON.parse(e.packet),close:!!e.final,sent:!!e.sent})),
    } : null;
  }
  function getByIssue(issueNumber, issueId) {
    const row = entryByIssue.get(issueNumber, issueId);
    return row ? {
      issue:JSON.parse(row.issue), command:JSON.parse(row.command),
      events:history.all(row.id).map(e => ({packet:JSON.parse(e.packet),close:!!e.final,sent:!!e.sent})),
    } : null;
  }
  function upsertReceipt({
    issueNumber, issueId, requestId = null, lastProvenStep = null, outcome = null,
    reason = null, brokerId = null, messageId = null, dispatchState = null, updatedAt = Date.now(),
  }) {
    const existing = selectReceipt.get(issueNumber, issueId);
    const nextStep = mergeStep(existing?.last_proven_step ?? null, lastProvenStep);
    const nextRequestId = requestId ?? existing?.request_id ?? null;
    const nextBrokerId = brokerId ?? existing?.broker_id ?? null;
    const nextMessageId = messageId ?? existing?.message_id ?? null;
    const nextDispatchState = dispatchState ?? existing?.dispatch_state ?? "none";
    const nextOutcome = outcome ?? existing?.outcome ?? null;
    const nextReason = outcome !== null ? reason : (reason ?? existing?.reason ?? null);
    db.prepare(`INSERT INTO intake_receipts(
        issue_number,issue_id,request_id,last_proven_step,outcome,reason,broker_id,message_id,dispatch_state,updated_at
      ) VALUES (?,?,?,?,?,?,?,?,?,?)
      ON CONFLICT(issue_number,issue_id) DO UPDATE SET
        request_id=excluded.request_id,
        last_proven_step=excluded.last_proven_step,
        outcome=excluded.outcome,
        reason=excluded.reason,
        broker_id=excluded.broker_id,
        message_id=excluded.message_id,
        dispatch_state=excluded.dispatch_state,
        updated_at=excluded.updated_at`).run(
      issueNumber, issueId, nextRequestId, nextStep, nextOutcome, nextReason,
      nextBrokerId, nextMessageId, nextDispatchState, updatedAt,
    );
    return formatReceipt(selectReceipt.get(issueNumber, issueId));
  }

  const openMaintenance = () => db.prepare(`SELECT request FROM maintenance m WHERE NOT EXISTS
    (SELECT 1 FROM events e WHERE e.id=m.request AND final=1) LIMIT 1`).get()?.request ?? null;

  return {
    get,
    getByIssue,
    openMaintenance,
    maintenance(id) {
      const row = db.prepare("SELECT * FROM maintenance WHERE request=?").get(id);
      return row ? {plan:JSON.parse(row.plan),phase:row.phase,
        approval:row.approval ? JSON.parse(row.approval) : null} : null;
    },
    // One maintenance request at a time, until it has a final answer.
    proposeMaintenance(id, plan) {
      return transaction(() => {
        if (openMaintenance()) return false;
        db.prepare("INSERT INTO maintenance(request,plan,phase) VALUES (?,?,'approval')").run(id,JSON.stringify(plan));
        return true;
      });
    },
    // Consumes the decision once, before any restart is attempted.
    authorizeMaintenance(id, approval) {
      transaction(() => {
        const r = db.prepare(`UPDATE maintenance SET phase='running',approval=? WHERE request=? AND phase='approval'
          AND NOT EXISTS (SELECT 1 FROM events e WHERE e.id=maintenance.request AND final=1)`)
          .run(JSON.stringify(approval),id);
        if (!r.changes) throw new Error("Missing or previously consumed maintenance approval");
      });
    },
    hasIssue(issueNumber, issueId) {
      return !!entryByIssue.get(issueNumber, issueId);
    },
    receipt(issueNumber, issueId) {
      return formatReceipt(selectReceipt.get(issueNumber, issueId));
    },
    receiptByRequest(requestId) {
      return formatReceipt(selectReceiptByRequest.get(requestId));
    },
    receipts() {
      return db.prepare("SELECT * FROM intake_receipts ORDER BY issue_number, issue_id").all().map(formatReceipt);
    },
    recordReceipt(patch) {
      return transaction(() => upsertReceipt(patch));
    },
    logIntake({
      issueNumber, issueId = null, requestId = null, outcome,
      lastProvenStep = null, reason, brokerId = null, messageId = null, recordedAt = Date.now(),
    }) {
      return transaction(() => {
        const last = db.prepare(`SELECT issue_number,issue_id,request_id,outcome,reason
          FROM intake_log WHERE issue_number=? ORDER BY seq DESC LIMIT 1`).get(issueNumber);
        if (last && last.issue_id === issueId && last.request_id === requestId &&
            last.outcome === outcome && last.reason === reason) return false;
        db.prepare(`INSERT INTO intake_log(
            issue_number,issue_id,request_id,outcome,last_proven_step,reason,broker_id,message_id,recorded_at
          ) VALUES (?,?,?,?,?,?,?,?,?)`).run(
          issueNumber, issueId, requestId, outcome, lastProvenStep, reason, brokerId, messageId, recordedAt,
        );
        return true;
      });
    },
    intakeLog() {
      return db.prepare("SELECT * FROM intake_log ORDER BY seq").all().map(row => ({
        seq: row.seq,
        issueNumber: row.issue_number,
        issueId: row.issue_id,
        requestId: row.request_id,
        outcome: row.outcome,
        lastProvenStep: row.last_proven_step,
        reason: row.reason,
        brokerId: row.broker_id,
        messageId: row.message_id,
        recordedAt: row.recorded_at,
      }));
    },
    claimSend(id, at = Date.now()) {
      return transaction(() => {
        const row = db.prepare("SELECT number,node FROM requests WHERE id=?").get(id);
        if (!row) return false;
        const events = history.all(id).map(e => ({ packet: JSON.parse(e.packet), close: !!e.final }));
        if (events.some(e => e.close || ["sending", "forwarded", "unknown", "reply", "decision", "rejected", "completed", "failed"].includes(e.packet.status)))
          return false;
        const existing = selectReceipt.get(row.number, row.node);
        const state = existing?.dispatch_state ?? "none";
        if (state !== "none" && state !== "held") return false;
        upsertReceipt({
          issueNumber: row.number,
          issueId: row.node,
          requestId: id,
          lastProvenStep: "accepted",
          outcome: "accepted",
          reason: null,
          dispatchState: "claimed",
          updatedAt: at,
        });
        return true;
      });
    },
    markDispatch(id, dispatchState, patch = {}) {
      return transaction(() => {
        const row = db.prepare("SELECT number,node FROM requests WHERE id=?").get(id);
        if (!row) return null;
        return upsertReceipt({
          ...patch,
          issueNumber: row.number,
          issueId: row.node,
          requestId: id,
          dispatchState,
        });
      });
    },
    register(plan, phase, consent) {
      db.prepare("INSERT INTO pilot_sessions(alias,request,owner,plan,phase,approval) VALUES (?,?,?,?,?,?)")
        .run(plan.target,plan.id,plan.owner,JSON.stringify(plan),phase,consent?JSON.stringify(consent):null);
    },
    session(alias) {
      const row = db.prepare("SELECT * FROM pilot_sessions WHERE alias=?").get(alias);
      if (!row) return null;
      return {...JSON.parse(row.plan),phase:row.phase,sessionId:row.session,generation:row.generation};
    },
    launchConsent(requestId) {
      const row=db.prepare("SELECT approval FROM pilot_sessions WHERE request=?").get(requestId);
      return row?.approval ? JSON.parse(row.approval) : null;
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
    queueReplyCheck(id,readyAt) {
      db.prepare("INSERT OR IGNORE INTO reply_checks(id,ready_at) VALUES(?,?)").run(id,readyAt);
    },
    replyCheckDue(id,now) {
      return !!db.prepare("SELECT 1 FROM reply_checks WHERE id=? AND ready_at<=? AND consumed=0").get(id,now);
    },
    consumeReplyCheck(id) {
      return db.prepare(`UPDATE reply_checks SET consumed=1 WHERE id=? AND consumed=0
        AND NOT EXISTS(SELECT 1 FROM events WHERE id=? AND final=1)`).run(id,id).changes===1;
    },
    authorize(id, approval) {
      transaction(()=>{
        const r=db.prepare(`UPDATE pilot_sessions SET phase='starting',approval=?
          WHERE request=? AND phase='approval'
          AND NOT EXISTS (SELECT 1 FROM events e WHERE e.id=pilot_sessions.request AND final=1)`)
          .run(JSON.stringify(approval),id);
        if (!r.changes) throw new Error("Missing or previously consumed approval request");
        // The exclusive relay owns paired launches. If it disappears before
        // recording ready, recovery must never present the challenge again.
        // An independent interactive approver can still be active on restart.
        if (approval.source==="chatgpt-dot") {
          const row=db.prepare("SELECT number,node FROM requests WHERE id=?").get(id);
          upsertReceipt({issueNumber:row.number,issueId:row.node,requestId:id,
            dispatchState:"claimed",outcome:"starting",updatedAt:Date.parse(approval.grantedAt)});
        }
      });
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
    append(id,status,text,close=false,expectedPhase,directReceipt) {
      return transaction(() => {
        if (expectedPhase && db.prepare("SELECT phase FROM pilot_sessions WHERE request=?").get(id)?.phase!==expectedPhase)
          throw new Error("Request phase changed during review");
        const previous = db.prepare("SELECT packet,final FROM events WHERE id=? ORDER BY seq DESC LIMIT 1").get(id);
        const last = previous && JSON.parse(previous.packet);
        // A ready launch can be observed by two concurrent collectors. Only
        // the transaction that creates the sending packet can submit input.
        if (status==="sending" && last && !["ready","started"].includes(last.status)) return null;
        if (last && last.status === status && last.text === text && !!previous.final === close) return last;
        if (previous?.final) throw new Error("Already answered");
        const packet = {id,seq:(last?.seq ?? 0)+1,status,text};
        db.prepare("INSERT INTO events(id,seq,packet,final) VALUES(?,?,?,?)")
          .run(id,packet.seq,JSON.stringify(packet),Number(close));
        if (close && status==="rejected")
          db.prepare("UPDATE pilot_sessions SET phase='rejected' WHERE request=? AND session IS NULL").run(id);
        if (directReceipt) {
          const row=db.prepare("SELECT number,node FROM requests WHERE id=?").get(id);
          upsertReceipt({issueNumber:row.number,issueId:row.node,requestId:id,
            outcome:status,...directReceipt});
        }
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
