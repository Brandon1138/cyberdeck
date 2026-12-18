import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, realpath, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { createQueue, workerPoll } from "./bridge.mjs";
import { createScoutRunner, reviewKind } from "./scout.mjs";

const id = () => Date.now() + "-" + randomUUID();
const role = () => randomBytes(32).toString("hex");
async function fixture(t, options = {}) {
  const root = await realpath(await mkdtemp(join(tmpdir(), "cd-review-")));
  t.after(() => rm(root, { force: true, recursive: true }));
  const actor = randomUUID(), sessionId = randomUUID(), jobId = id();
  const socketPath = join(root, "no-live-broker.sock"), receiptPath = join(root, "receipt.jsonl");
  const artifactRoot = join(root, "scouts"), reportPath = join(artifactRoot, sessionId, "card.md");
  await writeFile(join(root, "README.md"), "# Fixture\n");
  await mkdir(join(artifactRoot, sessionId), { recursive: true });
  await writeFile(reportPath, "QUESTION\nFixture\n\nVERDICT\nREFUTED\n\nBASIS\ndirect-source\n\nFINDING\nrust-test\n\nEVIDENCE\nprivate-marker\n");
  const effectiveState = { permissions: "read-only", leasePolicy: "expire-and-discard" };
  const calls = [];
  let row;
  const rpc = async (method, params) => {
    calls.push(method);
    switch (method) {
      case "agent.actor.describe":
        return { actorSessionId: actor, familyHolderSessionId: actor, status: "bound", bound: true,
          scope: options.fleet ? { kind: "fleet" } : { kind: "workspace", cwd: root },
          executionState: "active", familyKey: options.fleet ? "fleet" : "workspace:" + root,
          capabilities: ["worker.start"] };
      case "scout.egress":
        return { root, enabled: true, grant: { root, authority: "operator", profile: "scout", provider: "cursor", access: "read-only" } };
      case "agent.worker.start":
        assert.ok((await readFile(receiptPath, "utf8")).includes(jobId));
        assert.equal(params.actorSessionId, actor);
        assert.equal(params.cwd, root);
        assert.equal(params.profile, "scout");
        assert.equal(params.leasePolicy, "expire-and-discard");
        assert.equal(params.brief.budget.maxWallClockMs, 90_000);
        assert.ok(params.brief.scope.includes("native/broker/src/runtime/terminal/tests.rs"));
        row = { name: params.name, id: sessionId, parentSessionId: actor, cwd: root, profile: "scout",
          provider: "cursor", effectiveState, scout: options.failure
            ? { launchFailure: { phase: "spawn", message: "private-marker" }, terminalState: "failed" }
            : { terminalState: "complete", reportState: "complete", reportPath } };
        if (options.lost) throw new Error("transport lost");
        return { sessionId, profile: "scout", provider: "cursor", effectiveState };
      case "session.list":
        return options.noMatch ? [{ ...row, cwd: "/different/project" }] : [row];
      case "local.worker.v1.snapshot":
        return { schemaVersion: 1, workers: [{ sessionId, parent: { sessionId: actor }, lifecycle: { terminal: true } }] };
      default:
        assert.fail("Unexpected method: " + method);
    }
  };
  const setup = { socketPath, root, receiptPath, artifactRoot, rpc,
    verifyCheckout: async () => !options.dirty, review: { actorSessionId: actor, approvedJobId: jobId } };
  return { jobId, sessionId, socketPath, receiptPath, setup, calls, run: await createScoutRunner(setup) };
}

test("HTTP enqueue, dedicated workspace actor and bounded report by session ID", async (t) => {
  const f = await fixture(t);
  const dispatcherToken = role(), workerToken = role(), reviewWorkerToken = role();
  const queue = createQueue({ dbPath: ":memory:", dispatcherToken, workerToken,
    reviewWorkerToken, reviewJobId: f.jobId }).listen(0, "127.0.0.1");
  await once(queue, "listening");
  t.after(() => new Promise(resolve => queue.close(resolve)));
  const queueUrl = "http://127.0.0.1:" + queue.address().port;
  const api = (path, body) => fetch(queueUrl + path, { method: body ? "POST" : "GET",
    headers: { authorization: "Bearer " + dispatcherToken, "content-type": "application/json" },
    body: body && JSON.stringify(body) });
  assert.equal((await api("/v1/jobs", { id: id(), kind: reviewKind })).status, 403);
  assert.equal((await api("/v1/jobs", { id: f.jobId, kind: reviewKind, prompt: "not allowed" })).status, 400);
  assert.equal((await api("/v1/jobs", { id: f.jobId, kind: reviewKind })).status, 200);
  assert.equal(await workerPoll({ queueUrl, workerToken, socketPath: f.socketPath })(), false);
  assert.equal(await workerPoll({ queueUrl, workerToken: reviewWorkerToken, socketPath: f.socketPath, runReview: f.run })(), true);
  const row = await (await api("/v1/jobs/" + f.jobId)).json();
  assert.equal(row.state, "complete");
  assert.deepEqual(row.result, { status: "review-complete", outcome: "rust-test", sessionId: f.sessionId });
  assert.ok(!JSON.stringify(row).includes("private-marker"));
  assert.deepEqual(f.calls, ["agent.actor.describe", "scout.egress", "agent.worker.start", "local.worker.v1.snapshot", "session.list"]);
});

test("wrong job, dirty checkout and fleet actor all fail before the launch receipt", async (t) => {
  const f = await fixture(t);
  assert.deepEqual(await f.run(id()), { status: "review-unavailable", reason: "not-armed" });
  assert.deepEqual(f.calls, []);
  for (const [options, reason] of [[{ dirty: true }, "checkout-mismatch"], [{ fleet: true }, "actor-not-ready"]]) {
    const blocked = await fixture(t, options);
    assert.deepEqual(await blocked.run(blocked.jobId), { status: "review-unavailable", reason });
    assert.ok(!blocked.calls.includes("agent.worker.start"));
    await assert.rejects(() => stat(blocked.receiptPath), { code: "ENOENT" });
  }
});

test("lost launch reply reconciles the exact row; restarting cannot launch again", async (t) => {
  const f = await fixture(t, { lost: true });
  assert.deepEqual(await f.run(f.jobId), { status: "review-complete", outcome: "rust-test", sessionId: f.sessionId });
  const restarted = await createScoutRunner(f.setup);
  assert.deepEqual(await restarted(f.jobId), { status: "review-unavailable", reason: "not-armed" });
  assert.equal(f.calls.filter(m => m === "agent.worker.start").length, 1);
});

test("missing reconciliation evidence stays unconfirmed, a launch-failure row isn't a report", async (t) => {
  const uncertain = await fixture(t, { lost: true, noMatch: true });
  assert.deepEqual(await uncertain.run(uncertain.jobId), { status: "review-unavailable", reason: "launch-unconfirmed" });
  const failed = await fixture(t, { lost: true, failure: true });
  assert.deepEqual(await failed.run(failed.jobId), { status: "review-unavailable", reason: "launch-failed", sessionId: failed.sessionId });
});
