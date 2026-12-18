import { createHash, randomBytes, timingSafeEqual } from "node:crypto";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { createConnection } from "node:net";
import { isAbsolute } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";
import { createScoutRunner, scoutKind, scoutFailures, scoutOutcomes, reviewKind, reviewOutcomes, reviewFailures } from "./scout.mjs";

const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const token = /^[a-f0-9]{64}$/;
// The issuance time is part of the idempotency key and cannot change on retry.
const validId = (value) => typeof value === "string" && value.length === 50 &&
  /^\d{13}-/.test(value) && uuid.test(value.slice(14));
const validToken = (value) => typeof value === "string" && value.length === 64 && token.test(value);
const digest = (value) => createHash("sha256").update(value).digest();
const equals = (value, hash) => typeof value === "string" && timingSafeEqual(digest(value), hash);
const kind = "worker-status";
const queueMs = 10 * 60_000;
const claimMs = 30_000;
const scoutClaimMs = 240_000;
const allowedClockLeadMs = 60_000;
const retentionMs = 24 * 60 * 60_000;
const maxJobs = 512;

function assertToken(value) {
  if (!validToken(value)) throw new Error("Expected a 32-byte lowercase hex token");
}

class BadRequest extends Error {}

async function readJson(req) {
  if (req.headers["content-type"]?.split(";")[0] !== "application/json") throw new BadRequest();
  const chunks = [];
  let length = 0;
  for await (const chunk of req) {
    length += chunk.length;
    if (length > 1024) throw new BadRequest();
    chunks.push(chunk);
  }
  try {
    const value = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    if (!value || Array.isArray(value) || typeof value !== "object") throw new BadRequest();
    return value;
  } catch {
    throw new BadRequest();
  }
}

const validSessionId = (v) => typeof v === "string" && /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(v);
function validatedResult(value, jobKind) {
  if (jobKind === reviewKind) {
    if (value?.status === "review-complete" && Object.keys(value).length === 3 &&
        validSessionId(value.sessionId) && reviewOutcomes.includes(value.outcome)) {
      return { status: value.status, sessionId: value.sessionId, outcome: value.outcome };
    }
    const hasSession = value?.sessionId !== undefined;
    if (value?.status === "review-unavailable" && Object.keys(value).length === (hasSession ? 3 : 2) &&
        reviewFailures.includes(value.reason) && (!hasSession || validSessionId(value.sessionId))) {
      return { status: value.status, reason: value.reason, ...(hasSession ? { sessionId: value.sessionId } : {}) };
    }
    throw new BadRequest();
  }
  if (jobKind === scoutKind) {
    if (value?.status === "scout-complete" && Object.keys(value).length === 2 &&
        scoutOutcomes.includes(value.outcome)) return { status: value.status, outcome: value.outcome };
    if (value?.status === "scout-unavailable" && Object.keys(value).length === 2 &&
        scoutFailures.includes(value.reason)) return { status: value.status, reason: value.reason };
    throw new BadRequest();
  }
  if (value?.status === "broker-unavailable" && Object.keys(value).length === 1) return value;
  if (value?.status === "ok" && Object.keys(value).length === 4 &&
      [value.nonterminal, value.terminal].every((n) => Number.isSafeInteger(n) && n >= 0) &&
      typeof value.observedAt === "string" && value.observedAt.length === 24 && /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/.test(value.observedAt) &&
      Number.isFinite(Date.parse(value.observedAt))) {
    return { status: "ok", nonterminal: value.nonterminal, terminal: value.terminal, observedAt: value.observedAt };
  }
  throw new BadRequest();
}

export function createQueue({ dbPath, dispatcherToken, workerToken, scoutWorkerToken, reviewWorkerToken, reviewJobId, clock = Date.now }) {
  assertToken(dispatcherToken);
  assertToken(workerToken);
  if (scoutWorkerToken !== undefined) assertToken(scoutWorkerToken);
  if (reviewWorkerToken !== undefined) assertToken(reviewWorkerToken);
  if ((reviewWorkerToken !== undefined || reviewJobId !== undefined) &&
      (reviewWorkerToken === undefined || !validId(reviewJobId))) {
    throw new Error("Review mode requires its own token and one exact approved job ID");
  }
  const credentials = [dispatcherToken, workerToken, scoutWorkerToken, reviewWorkerToken].filter((v) => v !== undefined);
  if (new Set(credentials).size !== credentials.length) throw new Error("Use different role tokens");
  const reviewWorker = reviewWorkerToken === undefined ? null : digest("Bearer " + reviewWorkerToken);
  const scoutWorker = scoutWorkerToken === undefined ? null : digest("Bearer " + scoutWorkerToken);
  const dispatcher = digest("Bearer " + dispatcherToken);
  const worker = digest("Bearer " + workerToken);
  const db = new DatabaseSync(dbPath);
  db.exec(`PRAGMA busy_timeout=2000;
    CREATE TABLE IF NOT EXISTS bridge_jobs (
      id TEXT PRIMARY KEY, created INTEGER NOT NULL, deadline INTEGER NOT NULL,
      state TEXT NOT NULL, claim_hash BLOB, result TEXT,
      kind TEXT NOT NULL DEFAULT 'worker-status'
    ) STRICT;`);
  if (!db.prepare("PRAGMA table_info(bridge_jobs)").all().some((column) => column.name === "kind")) {
    db.exec("ALTER TABLE bridge_jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'worker-status'");
  }
  const find = db.prepare("SELECT * FROM bridge_jobs WHERE id = ?");
  const expire = db.prepare("UPDATE bridge_jobs SET state='expired', claim_hash=NULL WHERE state IN ('queued','running') AND deadline<=?");
  const prune = db.prepare("DELETE FROM bridge_jobs WHERE created<=?");
  const insert = db.prepare(`INSERT INTO bridge_jobs(id, created, deadline, state, kind)
    SELECT ?, ?, ?, 'queued', ? WHERE (SELECT COUNT(*) FROM bridge_jobs) < ? ON CONFLICT(id) DO NOTHING`);
  const claim = db.prepare(`UPDATE bridge_jobs SET state='running', deadline=?, claim_hash=?
    WHERE id=(SELECT id FROM bridge_jobs WHERE state='queued' AND deadline>? AND kind=? AND (? IS NULL OR id=?) ORDER BY created, id LIMIT 1)
    RETURNING id`);
  const complete = db.prepare(`UPDATE bridge_jobs SET state='complete', result=?, claim_hash=NULL
    WHERE id=? AND state='running' AND deadline>? AND claim_hash=? AND kind=?`);
  const project = (row) => ({
    id: row.id, kind: row.kind, state: row.state, createdAt: new Date(row.created).toISOString(),
    result: row.result ? JSON.parse(row.result) : null,
  });
  const html = readFileSync(new URL("./index.html", import.meta.url));
  const app = readFileSync(new URL("./browser.mjs", import.meta.url));
  const server = createServer({ requestTimeout: 10_000, headersTimeout: 5_000, maxHeaderSize: 4096 }, async (req, res) => {
    res.setHeader("Cache-Control", "no-store");
    res.setHeader("X-Content-Type-Options", "nosniff");
    res.setHeader("Referrer-Policy", "no-referrer");
    res.setHeader("Content-Security-Policy", "default-src 'none'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; form-action 'none'; base-uri 'none'");
    const send = (status, data) => {
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(data));
    };
    try {
      if (req.method === "GET" && (req.url === "/" || req.url === "/browser.mjs")) {
        const page = req.url === "/";
        res.writeHead(200, { "Content-Type": page ? "text/html; charset=utf-8" : "text/javascript; charset=utf-8" });
        return res.end(page ? html : app);
      }
      const auth = req.headers.authorization;
      const isWorker = req.url === "/v1/claim" || req.url === "/v1/complete";
      const workerKind = equals(auth, worker) ? kind : scoutWorker && equals(auth, scoutWorker) ? scoutKind
        : reviewWorker && equals(auth, reviewWorker) ? reviewKind : null;
      if (isWorker ? !workerKind : !equals(auth, dispatcher)) return send(401, { error: "unauthorized" });

      if (req.method === "POST" && req.url === "/v1/jobs") {
        const { id, kind: jobKind = kind, ...extra } = await readJson(req);
        if (!validId(id) || Object.keys(extra).length ||
            ![kind, scoutKind, reviewKind].includes(jobKind)) throw new BadRequest();
        if (jobKind === scoutKind && !scoutWorker) return send(403, { error: "scout-not-enabled" });
        if (jobKind === reviewKind && (!reviewWorker || id !== reviewJobId)) {
          return send(403, { error: "review-not-armed" });
        }
        const now = clock();
        prune.run(now - retentionMs);
        expire.run(now);
        const existing = find.get(id);
        if (existing) return existing.kind === jobKind ? send(200, project(existing)) : send(409, { error: "request-kind-mismatch" });
        const issuedAt = Number(id.slice(0, 13));
        if (issuedAt > now + allowedClockLeadMs) return send(400, { error: "clock-ahead" });
        if (issuedAt <= now - queueMs) return send(410, { error: "request-id-expired" });
        insert.run(id, now, now + queueMs, jobKind, maxJobs);
        const row = find.get(id);
        return row ? send(200, project(row)) : send(429, { error: "queue-full" });
      }
      const id = req.url?.startsWith("/v1/jobs/") ? req.url.slice("/v1/jobs/".length) : null;
      if (req.method === "GET" && validId(id)) {
        const now = clock();
        prune.run(now - retentionMs);
        expire.run(now);
        const row = find.get(id);
        return row ? send(200, project(row)) : send(404, { error: "not-found" });
      }
      if (req.method === "POST" && req.url === "/v1/claim") {
        if (Object.keys(await readJson(req)).length) throw new BadRequest();
        const now = clock();
        expire.run(now);
        const claimToken = randomBytes(32).toString("hex");
        const eligibleId = workerKind === reviewKind ? reviewJobId : null;
        const row = claim.get(now + (workerKind === kind ? claimMs : scoutClaimMs), digest(claimToken),
          now, workerKind, eligibleId, eligibleId);
        return send(200, { job: row ? { id: row.id, kind: workerKind, claimToken } : null });
      }
      if (req.method === "POST" && req.url === "/v1/complete") {
        const { id, claimToken, result, ...extra } = await readJson(req);
        if (!validId(id) || !validToken(claimToken) || Object.keys(extra).length) throw new BadRequest();
        const bounded = validatedResult(result, workerKind);
        const changed = complete.run(JSON.stringify(bounded), id, clock(), digest(claimToken), workerKind).changes;
        return changed ? send(200, { accepted: true }) : send(409, { error: "claim-not-current" });
      }
      return send(404, { error: "not-found" });
    } catch (error) {
      if (!res.headersSent && !res.destroyed) {
        return error instanceof BadRequest ? send(400, { error: "invalid-request" }) : send(500, { error: "queue-unavailable" });
      }
    }
  });
  server.once("close", () => db.close());
  return server;
}

// Never forward a raw broker frame or select a broker method from remote input.
export function readWorkerStatus(socketPath, connect = createConnection) {
  return new Promise((resolve) => {
    const socket = connect(socketPath);
    let size = 0;
    const chunks = [];
    const finish = (result = { status: "broker-unavailable" }) => {
      clearTimeout(deadline);
      socket.destroy();
      resolve(result);
    };
    const deadline = setTimeout(finish, 3000);
    socket.once("connect", () => socket.write(JSON.stringify({
      type: "request", id: 1, method: "local.worker.v1.snapshot", params: { schemaVersion: 1 },
    }) + "\n"));
    socket.once("error", () => finish());
    socket.once("end", () => finish());
    socket.on("data", (chunk) => {
      const newline = chunk.indexOf(10);
      const part = newline < 0 ? chunk : chunk.subarray(0, newline);
      size += part.length;
      if (size > 8 * 1024 * 1024) return finish();
      chunks.push(part);
      if (newline < 0) return;
      try {
        const frame = JSON.parse(Buffer.concat(chunks).toString("utf8"));
        if (frame.type !== "response" || frame.id !== 1 || frame.ok !== true ||
            frame.result?.schemaVersion !== 1 || !Array.isArray(frame.result.workers) ||
            typeof frame.result.generatedAt !== "string") return finish();
        let terminal = 0;
        for (const row of frame.result.workers) {
          if (typeof row?.lifecycle?.terminal !== "boolean") return finish();
          if (row.lifecycle.terminal) terminal++;
        }
        finish({ status: "ok", terminal, nonterminal: frame.result.workers.length - terminal,
          observedAt: new Date(frame.result.generatedAt).toISOString() });
      } catch {
        finish();
      }
    });
  });
}

export function workerPoll({ queueUrl, workerToken, socketPath, connect, runScout, runReview }) {
  if (runScout && runReview) throw new Error("Select one worker role");
  const expectedKind = runReview ? reviewKind : runScout ? scoutKind : kind;
  assertToken(workerToken);
  if (!isAbsolute(socketPath ?? "")) throw new Error("Set an absolute Cyberdeck broker socket path");
  const url = new URL(queueUrl);
  const loopback = ["127.0.0.1", "[::1]", "localhost"].includes(url.hostname);
  if ((url.protocol !== "https:" && !(loopback && url.protocol === "http:")) ||
      url.username || url.password || url.pathname !== "/" || url.search || url.hash) {
    throw new Error("Use a dedicated HTTPS origin (loopback HTTP is supported for local testing)");
  }
  async function post(path, body) {
    const response = await fetch(new URL(path, url), {
      method: "POST", redirect: "error", signal: AbortSignal.timeout(5000),
      headers: { authorization: "Bearer " + workerToken, "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error("Queue request failed: " + response.status);
    return response.json();
  }
  return async () => {
    const { job } = await post("/v1/claim", {});
    if (job === null) return false;
    if (job?.kind !== expectedKind || !validId(job.id) ||
        !validToken(job.claimToken)) throw new Error("Invalid claim");
    const run = runReview ?? runScout;
    const result = await (run ? run(job.id) : readWorkerStatus(socketPath, connect));
    await post("/v1/complete", { id: job.id, claimToken: job.claimToken, result });
    return true;
  };
}

async function main(mode, env) {
  if (mode === "queue") {
    process.umask(0o077);
    if (!isAbsolute(env.BRIDGE_DB ?? "")) throw new Error("Set BRIDGE_DB to an absolute path in a private directory");
    const port = Number(env.BRIDGE_PORT ?? 8751);
    if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error("Invalid BRIDGE_PORT");
    createQueue({ dbPath: env.BRIDGE_DB, dispatcherToken: env.BRIDGE_DISPATCH_TOKEN,
      workerToken: env.BRIDGE_WORKER_TOKEN, scoutWorkerToken: env.BRIDGE_SCOUT_WORKER_TOKEN,
      reviewWorkerToken: env.BRIDGE_REVIEW_WORKER_TOKEN, reviewJobId: env.BRIDGE_REVIEW_JOB_ID }).listen(port, "127.0.0.1", () => {
      console.log("Status queue listening on loopback at port " + port);
    });
  } else if (mode === "worker") {
    const poll = workerPoll({ queueUrl: env.BRIDGE_URL, workerToken: env.BRIDGE_WORKER_TOKEN,
      socketPath: env.BRIDGE_BROKER_SOCKET });
    let previouslyFailed = false;
    for (;;) {
      try {
        await poll();
        if (previouslyFailed) console.error("Queue connection recovered");
        previouslyFailed = false;
      } catch {
        if (!previouslyFailed) console.error("Queue request failed; will poll again");
        previouslyFailed = true;
      }
      await sleep(previouslyFailed ? 10_000 : 3000);
    }
  } else if (mode === "scout-worker") {
    const socketPath = env.BRIDGE_BROKER_SOCKET;
    const runScout = await createScoutRunner({
      socketPath, root: env.BRIDGE_SCOUT_ROOT, receiptPath: env.BRIDGE_SCOUT_RECEIPT,
      artifactRoot: env.BRIDGE_SCOUT_ARTIFACT_ROOT,
    });
    const poll = workerPoll({ queueUrl: env.BRIDGE_URL, workerToken: env.BRIDGE_SCOUT_WORKER_TOKEN,
      socketPath, runScout });
    const deadline = Date.now() + queueMs;
    while (Date.now() < deadline) {
      if (await poll()) { console.log("One Scout result sent; poller stopped"); return; }
      await sleep(3000);
    }
    console.log("No Scout was claimed; poller stopped");
  } else if (mode === "review-worker") {
    const socketPath = env.BRIDGE_BROKER_SOCKET;
    const runReview = await createScoutRunner({
      socketPath, root: env.BRIDGE_REVIEW_ROOT, receiptPath: env.BRIDGE_REVIEW_RECEIPT,
      review: { actorSessionId: env.BRIDGE_REVIEW_ACTOR, approvedJobId: env.BRIDGE_REVIEW_JOB_ID },
    });
    const poll = workerPoll({ queueUrl: env.BRIDGE_URL, workerToken: env.BRIDGE_REVIEW_WORKER_TOKEN,
      socketPath, runReview });
    const deadline = Date.now() + queueMs;
    while (Date.now() < deadline) {
      if (await poll()) { console.log("Review result sent; poller stopped"); return; }
      await sleep(3000);
    }
    console.log("No review was claimed; poller stopped");
  } else {
    throw new Error("Usage: node bridge.mjs queue|worker|scout-worker|review-worker");
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  main(process.argv[2], process.env).catch((error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
