import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, rm, stat, symlink, writeFile } from "node:fs/promises";
import { realpathSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { DatabaseSync } from "node:sqlite";
import { createQueue, workerPoll } from "./bridge.mjs";
import { createScoutRunner, scoutKind } from "./scout.mjs";

const actor = randomUUID();
const worker = randomUUID();
const freshId = () => Date.now() + "-" + randomUUID();
const card = [
  "QUESTION", "Scope check", "", "VERDICT", "SUPPORTED",
  "", "BASIS", "direct-source", "", "FINDING", "not for remote output",
  "", "EVIDENCE", "private-source-marker",
  "", "COVERAGE", "README.md only", "", "CAVEAT", "None", "", "NEXT PROBE", "None",
  "",
].join("\n");

async function fixture(t, override = {}) {
  const root = realpathSync(await mkdtemp(join(tmpdir(), "cd-scout-")));
  const receiptPath = join(root, "permit-receipt.jsonl");
  const socketPath = join(root, "not-a-live-broker.sock");
  t.after(() => rm(root, { force: true, recursive: true }));
  await writeFile(join(root, "README.md"), "# Test project\n\nRun the test suite locally.\n");
  const artifactRoot = join(root, "scouts");
  const path = join(artifactRoot, worker, "card.md");
  await mkdir(join(artifactRoot, worker), { recursive: true });
  if (override.symlink) {
    await writeFile(join(root, "external.md"), card);
    await symlink(join(root, "external.md"), path);
  } else {
    await writeFile(path, card);
  }
  const calls = [];
  const rpc = async (method, params) => {
    calls.push({ method, params });
    if (method === "strigoi.inspect") return {
      readiness: "ready", ownership: "owned", state: { desired: "enabled", activeBinding: { sessionId: actor } },
    };
    if (method === "scout.egress") return override.denied ? { root, enabled: false } : {
      root, enabled: true, grant: {
        root, authority: "operator", profile: "scout", provider: "cursor", access: "read-only",
      },
    };
    if (method === "agent.worker.start") {
      assert.match(await readFile(receiptPath, "utf8"), /jobId/);
      if (override.lost) throw new Error("launch response lost");
      return { sessionId: worker, profile: "scout", provider: "cursor", effectiveState: {
        permissions: "read-only", leasePolicy: "expire-and-discard",
      } };
    }
    if (method === "local.worker.v1.snapshot") return { schemaVersion: 1, workers: [{
      sessionId: worker, parent: { sessionId: actor }, lifecycle: { terminal: true },
    }, { sessionId: randomUUID(), lifecycle: { terminal: true }, private: "not for export" }] };
    if (method === "session.list") return [{ id: worker, profile: "scout", parentSessionId: actor,
      scout: { terminalState: override.unstable ? "failed" : "complete", reportState: "complete", reportPath: path } }];
    assert.fail("Unexpected method " + method);
  };
  return { root, receiptPath, socketPath, artifactRoot, calls, rpc, runner: await createScoutRunner({ root, receiptPath, socketPath, artifactRoot, rpc }) };
}

async function host(t, { enabled = true, dbPath = ":memory:" } = {}) {
  const secret = () => randomBytes(32).toString("hex");
  const dispatcherToken = secret();
  const workerToken = secret();
  const scoutWorkerToken = secret();
  const queue = createQueue({ dbPath, dispatcherToken, workerToken,
    ...(enabled ? { scoutWorkerToken } : {}) }).listen(0, "127.0.0.1");
  await once(queue, "listening");
  t.after(() => new Promise((resolve) => queue.close(resolve)));
  const queueUrl = "http://127.0.0.1:" + queue.address().port;
  const api = (path, body, auth = dispatcherToken) => fetch(queueUrl + path, {
    method: body === undefined ? "GET" : "POST", headers: {
      authorization: "Bearer " + auth, "content-type": "application/json",
    }, body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { api, queueUrl, workerToken, scoutWorkerToken };
}

test("fixed scoped brief gets one native read-only Scout under the resident and returns only a verdict", async (t) => {
  const { runner, calls, root, socketPath, receiptPath } = await fixture(t);
  const { api, queueUrl, workerToken, scoutWorkerToken } = await host(t);
  const id = freshId();
  const request = { id, kind: scoutKind };
  assert.equal((await api("/v1/jobs", { ...request, prompt: "should be rejected" })).status, 400);
  assert.equal((await api("/v1/jobs", request)).status, 200);
  assert.equal((await api("/v1/jobs", { id })).status, 409);
  assert.equal(await workerPoll({ queueUrl, workerToken, socketPath })(), false);
  assert.equal(await workerPoll({ queueUrl, workerToken: scoutWorkerToken, socketPath, runScout: runner })(), true);
  const result = await (await api("/v1/jobs/" + id)).json();
  assert.equal(result.state, "complete");
  assert.deepEqual(result.result, { status: "scout-complete", outcome: "documented" });
  assert.equal(JSON.stringify(result).includes("private-source-marker"), false);
  assert.deepEqual(calls.map((row) => row.method), [
    "strigoi.inspect", "scout.egress", "agent.worker.start", "local.worker.v1.snapshot", "session.list",
  ]);
  assert.deepEqual(calls[1].params, { root });
  const launched = calls[2].params;
  assert.equal(launched.actorSessionId, actor);
  assert.equal(launched.cwd, root);
  assert.equal(launched.profile, "scout");
  assert.equal(launched.leasePolicy, "expire-and-discard");
  assert.deepEqual(launched.brief.scope, ["README.md"]);
  assert.equal(launched.brief.budget.maxWallClockMs, 90_000);
  assert.equal((await stat(receiptPath)).mode & 0o777, 0o600);
});

test("Scout is opt-in and separate worker credentials cannot claim or finish the other job type", async (t) => {
  const disabled = await host(t, { enabled: false });
  assert.equal((await disabled.api("/v1/jobs", { id: freshId(), kind: scoutKind })).status, 403);
  const { api, workerToken, scoutWorkerToken } = await host(t);
  const id = freshId();
  await api("/v1/jobs", { id, kind: scoutKind });
  assert.deepEqual(await (await api("/v1/claim", {}, workerToken)).json(), { job: null });
  const { job } = await (await api("/v1/claim", {}, scoutWorkerToken)).json();
  const envelope = { id, claimToken: job.claimToken, result: { status: "scout-complete", outcome: "documented" } };
  assert.equal((await api("/v1/complete", envelope, workerToken)).status, 400);
  assert.equal((await api("/v1/complete", { ...envelope, result: { ...envelope.result, path: "/private" } }, scoutWorkerToken)).status, 400);
  assert.equal((await api("/v1/complete", envelope, scoutWorkerToken)).status, 200);
});

test("missing exact-root egress grant does not launch or create a receipt", async (t) => {
  const { calls, runner, receiptPath } = await fixture(t, { denied: true });
  assert.deepEqual(await runner(freshId()), { status: "scout-unavailable", reason: "egress-not-granted" });
  assert.equal(calls.some(({ method }) => method === "agent.worker.start"), false);
  await assert.rejects(() => stat(receiptPath), { code: "ENOENT" });
});

test("a lost broker response never allows a second Scout, including across restart", async (t) => {
  const f = await fixture(t, { lost: true });
  assert.deepEqual(await f.runner(freshId()), { status: "scout-unavailable", reason: "launch-unconfirmed" });
  const restarted = await createScoutRunner(f);
  assert.deepEqual(await restarted(freshId()), { status: "scout-unavailable", reason: "not-armed" });
  assert.equal(f.calls.filter(({ method }) => method === "agent.worker.start").length, 1);
});

test("an unstable card is never reported as a successful Scout result", async (t) => {
  const { runner } = await fixture(t, { unstable: true });
  assert.deepEqual(await runner(freshId()), { status: "scout-unavailable", reason: "result-unavailable" });
});


test("the result reader rejects a report symlink out of the exact Scout directory", async (t) => {
  const { runner } = await fixture(t, { symlink: true });
  assert.deepEqual(await runner(freshId()), { status: "scout-unavailable", reason: "result-unavailable" });
});

test("an existing status queue upgrades in place and retains status jobs", async (t) => {
  const { root } = await fixture(t);
  const dbPath = join(root, "legacy.sqlite");
  const db = new DatabaseSync(dbPath);
  db.exec(`CREATE TABLE bridge_jobs (
    id TEXT PRIMARY KEY, created INTEGER NOT NULL, deadline INTEGER NOT NULL,
    state TEXT NOT NULL, claim_hash BLOB, result TEXT
  ) STRICT`);
  const id = freshId();
  db.prepare("INSERT INTO bridge_jobs(id, created, deadline, state) VALUES (?, ?, ?, 'queued')")
    .run(id, Date.now(), Date.now() + 30_000);
  db.close();
  const { api, workerToken, scoutWorkerToken } = await host(t, { dbPath });
  assert.deepEqual(await (await api("/v1/claim", {}, scoutWorkerToken)).json(), { job: null });
  const result = await (await api("/v1/claim", {}, workerToken)).json();
  assert.equal(result.job.id, id);
  assert.equal(result.job.kind, "worker-status");
});
