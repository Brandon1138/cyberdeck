import { createHash, timingSafeEqual } from "node:crypto";
import { mkdir, realpath, stat } from "node:fs/promises";
import { createServer } from "node:http";
import { createConnection } from "node:net";
import { isAbsolute } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";

const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const token = /^[a-f0-9]{64}$/;
const bodyLimit = 8192, replyLimit = 1200, queueLife = 10 * 60_000;
const budgetMs = 180_000;
const statuses = new Set(["completed", "failed", "stopped", "exited", "interrupted",
  "budget_exhausted", "provider-limit", "needs-input", "rejected"]);
const sha = (x) => createHash("sha256").update(x).digest();
const valid = (v, re) => typeof v === "string" && re.test(v);
const keys = (v, expected) => !!v && typeof v === "object" && !Array.isArray(v) &&
  Object.keys(v).sort().join(",") === expected;
export function codexSelection(v) {
  if (!keys(v, "effort,model,provider") || v.provider !== "codex" ||
      !valid(v.model,/^gpt-[a-z0-9][a-z0-9.-]{1,63}$/) ||
      !["low","medium","high"].includes(v.effort)) return null;
  return { provider:v.provider, model:v.model, effort:v.effort };
}
class BadRequest extends Error {}
async function readJson(req) {
  if (req.headers["content-type"]?.split(";")[0] !== "application/json") throw new BadRequest();
  const chunks = [];
  let size = 0;
  for await (const chunk of req) {
    size += chunk.length;
    if (size > bodyLimit) throw new BadRequest();
    chunks.push(chunk);
  }
  try { return JSON.parse(Buffer.concat(chunks).toString("utf8")); } catch { throw new BadRequest(); }
}

export function createQueue({ dbPath, dispatcherToken, macToken, clock = Date.now }) {
  if (![dispatcherToken, macToken].every(x => valid(x, token)) || dispatcherToken === macToken) {
    throw new Error("Use different 32-byte tokens for operator and Mac");
  }
  const dh = sha("Bearer " + dispatcherToken), mh = sha("Bearer " + macToken);
  const db = new DatabaseSync(dbPath);
  db.exec(`PRAGMA busy_timeout=2000;
    CREATE TABLE IF NOT EXISTS jobs(id TEXT PRIMARY KEY, brief TEXT NOT NULL, created INTEGER NOT NULL,
      state TEXT NOT NULL, session_id TEXT, result TEXT) STRICT;
    CREATE UNIQUE INDEX IF NOT EXISTS one_active ON jobs((1)) WHERE state IN ('queued','claimed','unknown');`);
  const select = db.prepare("SELECT * FROM jobs WHERE id=?");
  const pending = db.prepare("SELECT * FROM jobs WHERE state IN ('queued','claimed','unknown')");
  const insert = db.prepare("INSERT INTO jobs(id,brief,created,state) VALUES(?,?,?,'queued')");
  const claim = db.prepare("UPDATE jobs SET state='claimed' WHERE id=? AND state='queued'");
  const expire = db.prepare("UPDATE jobs SET state='expired' WHERE state='queued' AND created<=?");
  const observe = db.prepare("UPDATE jobs SET session_id=? WHERE id=? AND state='claimed' AND (session_id IS NULL OR session_id=?)");
  const finish = db.prepare("UPDATE jobs SET state=?,result=? WHERE id=? AND state='claimed'");
  const publicRow = (r) => ({ id: r.id, state: r.state, sessionId: r.session_id, result: r.result && JSON.parse(r.result) });
  const server = createServer({ headersTimeout: 5000, requestTimeout: 10000, maxHeaderSize: 4096 }, async (req, res) => {
    res.setHeader("Cache-Control", "no-store");
    const send = (status, data) => { res.writeHead(status, {"Content-Type":"application/json"}); res.end(JSON.stringify(data)); };
    try {
      if (req.method === "GET" && req.url === "/healthz") return send(200, { ok: true });
      const mac = ["/mac/next", "/mac/observe", "/mac/finish"].includes(req.url);
      const auth = req.headers.authorization;
      if (typeof auth !== "string" || !timingSafeEqual(sha(auth), mac ? mh : dh)) return send(401, { error: "unauthorized" });
      if (req.method === "GET" && req.url?.startsWith("/jobs/")) {
        const id = req.url.slice(6);
        if (!valid(id, uuid)) throw new BadRequest();
        expire.run(clock() - queueLife);
        const row = select.get(id);
        return row ? send(200, publicRow(row)) : send(404, { error: "not-found" });
      }
      if (req.method !== "POST") return send(404, { error: "not-found" });
      const data = await readJson(req);
      expire.run(clock() - queueLife);
      if (req.url === "/jobs") {
        if (!keys(data, "brief,id") || !valid(data.id, uuid) || typeof data.brief !== "string" ||
            !data.brief.trim() || data.brief.length > 2000) throw new BadRequest();
        const before = select.get(data.id);
        if (before) return before.brief === data.brief ? send(200, publicRow(before)) : send(409, {error:"id-conflict"});
        if (pending.get()) return send(409, { error: "workspace-busy-or-unresolved" });
        insert.run(data.id, data.brief, clock());
        return send(201, publicRow(select.get(data.id)));
      }
      if (req.url === "/mac/next") {
        if (!keys(data, "")) throw new BadRequest();
        const row = pending.get();
        if (!row || row.state === "unknown") return send(200, { job: null });
        if (row.state === "queued") claim.run(row.id);
        return send(200, { job: { id: row.id, brief: row.brief, sessionId: row.session_id } });
      }
      if (req.url === "/mac/observe") {
        if (!keys(data, "id,sessionId") || !valid(data.id, uuid) || !valid(data.sessionId, uuid)) throw new BadRequest();
        const n = observe.run(data.sessionId, data.id, data.sessionId).changes;
        return send(n ? 200 : 409, { accepted: !!n });
      }
      if (req.url === "/mac/finish") {
        if (!keys(data, "id,result") || !valid(data.id, uuid) || !keys(data.result, "status,text") ||
            ![...statuses, "unknown"].includes(data.result.status) || typeof data.result.text !== "string" ||
            data.result.text.length > replyLimit || (data.result.status !== "completed" && data.result.text !== "")) throw new BadRequest();
        const row = select.get(data.id), serialized = JSON.stringify(data.result);
        if (row?.result === serialized) return send(200, { accepted: true });
        if (data.result.status === "completed" && !row?.session_id) return send(409, { accepted: false });
        const n = finish.run(data.result.status === "unknown" ? "unknown" : "finished", serialized, data.id).changes;
        return send(n ? 200 : 409, { accepted: !!n });
      }
      return send(404, { error: "not-found" });
    } catch (e) {
      if (!res.headersSent && !res.destroyed) send(e instanceof BadRequest ? 400 : 500, { error:"request-failed" });
    }
  });
  server.once("close", () => db.close());
  return server;
}

export function brokerRpc(socketPath, connect = createConnection) {
  if (!isAbsolute(socketPath ?? "")) throw new Error("Use an absolute broker socket path");
  return (method, params, timeoutMs) => new Promise((resolve, reject) => {
    const s = connect(socketPath);
    const chunks = []; let size = 0;
    // Keep the former pilot list client's bound for large Fleet catalogs.
    const limit = (method==="session.list" ? 32 : 8) * 1024 * 1024;
    let written = false;
    const finish = (ok, value, brokerCode, stage) => {
      clearTimeout(timer); s.destroy();
      if (ok) return resolve(value);
      // Do not leak remote error messages, provider output or local paths.
      reject(Object.assign(new Error("Broker response unavailable"), {
        stage:stage ?? (written ? "response" : "connect"),
        brokerCode,
      }));
    };
    const timer = setTimeout(() => finish(false), timeoutMs);
    s.once("connect", () => {
      written = true;
      s.write(JSON.stringify({ type:"request",id:1,method,params })+"\n");
    });
    s.once("error", () => finish(false));
    s.once("end", () => finish(false));
    s.on("data", (chunk) => {
      const end = chunk.indexOf(10);
      const part = end >= 0 ? chunk.subarray(0,end) : chunk;
      size += part.length;
      if (size > limit) return finish(false,undefined,undefined,"protocol");
      chunks.push(part);
      if (end < 0) return;
      try {
        const row = JSON.parse(Buffer.concat(chunks).toString("utf8"));
        if (row.type !== "response" || row.id !== 1 || typeof row.ok!=="boolean")
          return finish(false,undefined,undefined,"protocol");
        finish(row.ok,row.result,row.ok ? undefined : row.error?.code,"broker");
      } catch { finish(false,undefined,undefined,"protocol"); }
    });
  });
}

export function createRunner({ receiptDb, actorId, root, rpc }) {
  if (!valid(actorId, uuid) || !isAbsolute(root ?? "")) throw new Error("Select an exact workspace actor and absolute root");
  const db = new DatabaseSync(receiptDb);
  db.exec(`PRAGMA synchronous=FULL;
    CREATE TABLE IF NOT EXISTS receipts(id TEXT PRIMARY KEY, digest TEXT NOT NULL,
       session_id TEXT, target INTEGER, wait_id TEXT, result TEXT) STRICT;`);
  const get = db.prepare("SELECT * FROM receipts WHERE id=?");
  const put = db.prepare("INSERT INTO receipts(id,digest) VALUES(?,?) ON CONFLICT(id) DO NOTHING");
  const save = db.prepare("UPDATE receipts SET session_id=?,target=? WHERE id=?");
  const ticket = db.prepare("UPDATE receipts SET wait_id=? WHERE id=?");
  const done = db.prepare("UPDATE receipts SET result=? WHERE id=?");
  const result = (status, text = "") => ({status,text});
  async function nativeRow(job, sessionId, selected) {
    try {
      const rows = await rpc("session.list",{},4000);
      if (!Array.isArray(rows)) return null;
      const r = rows.find(x=>x.id===sessionId);
      if (!r || r.name!=="501 workspace job "+job.id || r.cwd!==root ||
          r.parentSessionId!==actorId || r.kind!=="worker" || r.provider!=="codex" ||
          r.sandbox!=="read-only" || r.approvalMode!=="prompt" ||
          (selected && (r.model!==selected.model || r.effort!==selected.effort))) return null;
      return r;
    } catch { return null; }
  }
  function terminalResult(row) {
    if (row?.executionState==="cancelled") return result("stopped");
    if (row?.executionState==="failed" || row?.executionState==="errored") return result("failed");
    if (row?.executionState==="exited") return result("exited");
    return null;
  }
  async function run(job, observe, {reconcile=false}={}) {
    if (!valid(job?.id, uuid) || typeof job.brief !== "string" || !job.brief.trim() || job.brief.length > 2000) throw new BadRequest();
    const selected = job.selection === undefined ? undefined : codexSelection(job.selection);
    if (selected === null) return result("rejected");
    const digest = sha(selected ? JSON.stringify({brief:job.brief,selection:selected}) : job.brief).toString("hex");
    let row = get.get(job.id);
    if (row && row.digest !== digest) return result("unknown");
    if (reconcile) {
      // Read-only recovery path. Never runs admission or start, even with no receipt.
      if (!row?.session_id || (job.sessionId && job.sessionId !== row.session_id)) return null;
      const native=await nativeRow(job,row.session_id,selected);
      if (!native) return null;
      await observe(row.session_id);
      const terminal=terminalResult(native);
      if (!terminal) return null;
      let recovered=terminal;
      if (Number.isSafeInteger(row.target) && row.target>0) {
        try {
          const prior=await rpc("agent.worker.wait",{actorSessionId:actorId,
            targets:[{sessionId:row.session_id,completionTarget:row.target}],
            timeoutSeconds:1,maxResultChars:replyLimit,settleOnIntervention:true},5000);
          const completed=prior?.results?.find(x=>x.sessionId===row.session_id && x.provider==="codex" &&
            x.status==="completed" && x.turnOutcome!=="cancelled" &&
            Number.isSafeInteger(x.completedTurns) && x.completedTurns>=row.target &&
            typeof x.text==="string");
          if (prior?.wait?.state==="settled" && completed) recovered=result("completed",completed.text.slice(0,replyLimit));
        } catch { /* Terminal state is already verified for this exact worker. */ }
      }
      done.run(JSON.stringify(recovered),job.id);
      return recovered;
    }
    if (row?.result) {
      if (row.session_id) await observe(row.session_id);
      return JSON.parse(row.result);
    }
    const finalize = (r) => { done.run(JSON.stringify(r),job.id); return r; };
    if (!row) {
      let a;
      try { a = await rpc("agent.actor.describe",{actorSessionId:actorId},3000); } catch { return null; }
      if (a?.actorSessionId !== actorId || a.familyHolderSessionId !== actorId || a.bound !== true ||
          a.executionState !== "active" || a.scope?.kind !== "workspace" || a.scope.cwd !== root ||
          !a.familyKey?.startsWith("workspace:") || !a.capabilities?.includes("worker.start")) return result("rejected");
      // A receipt without a session is uncertainty, not permission to launch again.
      if (put.run(job.id,digest).changes !== 1) return null;
      let launched;
      try {
        const batch = await rpc("agent.worker.startMany",{actorSessionId:actorId,workers:[{
          provider:"codex",...(selected ?? {}),cwd:root,sandbox:"read-only",approvalMode:"prompt",
          name:"501 workspace job "+job.id,
          prompt:"Perform only this operator-approved task, in this workspace. Do not modify files, access other projects, use secrets, or send external messages. Return a brief result.\n\n"+job.brief,
          budget:{resource:"session",allocation:{unit:"wall-clock-ms",amount:budgetMs}},
        }]},45000);
        launched = Array.isArray(batch) && batch.length === 1 ? batch[0] : null;
      } catch { return finalize(result("unknown")); }
      if (launched?.ok === false) {
        if (valid(launched.error?.sessionId,uuid)) {
          save.run(launched.error.sessionId,null,job.id);
          // A broker error can carry a session without proving it is terminal.
          const failure = finalize(result("unknown"));
          await observe(launched.error.sessionId);
          return failure;
        }
        // Some errors can be raised after a launch. Without a confirmed session, fail closed.
        return finalize(result("unknown"));
      }
      if (launched?.ok !== true || launched.provider !== "codex" || launched.profile !== undefined ||
          !valid(launched.sessionId,uuid) || !Number.isSafeInteger(launched.completionTarget) || launched.completionTarget < 1) {
        return finalize(result("unknown"));
      }
      save.run(launched.sessionId,launched.completionTarget,job.id);
      if (selected && (launched.model!==selected.model || launched.effort!==selected.effort)) {
        const contradicted=(launched.model!==undefined && launched.model!==selected.model) ||
          (launched.effort!==undefined && launched.effort!==selected.effort);
        // Older brokers may omit projected fields from a start response. Corroborate only
        // missing fields in the exact managed session; never accept contradictory fields.
        if (contradicted || !await nativeRow(job,launched.sessionId,selected)) {
          const unknown=finalize(result("unknown"));
          await observe(launched.sessionId);
          return unknown;
        }
      }
      row = get.get(job.id);
    }
    if (!row.session_id || (job.sessionId && job.sessionId !== row.session_id)) return finalize(result("unknown"));
    await observe(row.session_id);
    let response;
    try {
      response = await rpc("agent.worker.wait",{actorSessionId:actorId,
        targets:[{sessionId:row.session_id,completionTarget:row.target}],
        timeoutSeconds:15,maxResultChars:replyLimit,settleOnIntervention:true,
        ...(row.wait_id ? {waitId:row.wait_id} : {}),
      },22000);
    } catch {
      const terminal=terminalResult(await nativeRow(job,row.session_id,selected));
      return terminal ? finalize(terminal) : null;
    }
    const snap = response?.results?.find(x=>x.sessionId===row.session_id && x.provider==="codex");
    if (response?.wait?.state === "incomplete" && valid(response.wait.resume?.waitId,uuid)) {
      ticket.run(response.wait.resume.waitId,job.id);
      return null;
    }
    if (response?.wait?.state === "timed-out") { ticket.run(null,job.id); return null; }
    // Never auto-answer permission prompts or dispatch a replacement.
    if (response?.wait?.state === "intervention-required") {
      // Do not approve the prompt or resend the brief. Track the existing worker until the
      // operator handles it or the broker-enforced budget terminates it.
      const native=await nativeRow(job,row.session_id,selected);
      const terminal=terminalResult(native);
      return terminal ? finalize(terminal) : null;
    }
    if (response?.wait?.state !== "settled" || !snap || !statuses.has(snap.status)) return null;
    if (snap.status === "completed" && (snap.turnOutcome === "cancelled" ||
        !Number.isSafeInteger(snap.completedTurns) || snap.completedTurns < row.target || typeof snap.text !== "string")) {
      return finalize(result("unknown"));
    }
    if (snap.status === "needs-input") {
      const native=await nativeRow(job,row.session_id,selected);
      const terminal=terminalResult(native);
      return terminal ? finalize(terminal) : null;
    }
    return finalize(result(snap.status,snap.status === "completed" ? snap.text.slice(0,replyLimit) : ""));
  }
  return {run,close:()=>db.close()};
}

function client(origin, macToken) {
  const url = new URL(origin);
  if (!valid(macToken,token) || url.protocol !== "https:" || url.username || url.password ||
      url.pathname !== "/" || url.search || url.hash) throw new Error("Use a private dedicated HTTPS origin and Mac token");
  return async (path, body) => {
    const r = await fetch(new URL(path,url),{method:"POST",redirect:"error",signal:AbortSignal.timeout(6000),
      headers:{authorization:"Bearer "+macToken,"content-type":"application/json"},body:JSON.stringify(body)});
    if (!r.ok) throw new Error("Operator queue unavailable");
    return r.json();
  };
}

async function main(mode, env) {
  process.umask(0o077);
  const dir = env.OPERATOR_STATE_DIR;
  if (!isAbsolute(dir ?? "")) throw new Error("State directory must be absolute");
  await mkdir(dir,{recursive:true,mode:0o700});
  const st = await stat(dir);
  if ((st.mode & 0o077) !== 0 || (process.getuid && st.uid !== process.getuid())) throw new Error("Keep the state directory owner-only");
  if (mode === "queue") {
    const server = createQueue({dbPath:dir+"/queue.sqlite",dispatcherToken:env.OPERATOR_DISPATCH_TOKEN,macToken:env.OPERATOR_MAC_TOKEN});
    // External binding is an explicit opt-in for a deployment with a TLS edge.
    const host = env.OPERATOR_CONTAINER_BIND === "1" ? "0.0.0.0" : "127.0.0.1";
    server.listen(8752,host,()=>console.log("Operator queue ready"));
  } else if (mode === "mac") {
    const root = await realpath(env.OPERATOR_WORKSPACE);
    const post = client(env.OPERATOR_ORIGIN,env.OPERATOR_MAC_TOKEN);
    const runner = createRunner({receiptDb:dir+"/receipts.sqlite",actorId:env.OPERATOR_ACTOR,root,rpc:brokerRpc(env.OPERATOR_BROKER_SOCKET)});
    for (;;) {
      try {
        const { job } = await post("/mac/next",{});
        if (job) {
          const result = await runner.run(job,(sessionId)=>post("/mac/observe",{id:job.id,sessionId}));
          if (result) await post("/mac/finish",{id:job.id,result});
        }
      } catch { /* Reconnect and observe the same durable job; never replace it. */ }
      await sleep(2500);
    }
  } else throw new Error("Usage: node operator.mjs queue|mac");
}
if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  main(process.argv[2],process.env).catch(e=>{console.error(e.message);process.exitCode=1;});
}
