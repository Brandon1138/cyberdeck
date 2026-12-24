import assert from "node:assert/strict";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { createConnection, createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { randomBytes, randomUUID } from "node:crypto";
import { test } from "node:test";
import { runInNewContext } from "node:vm";
import { createQueue, workerPoll } from "./bridge.mjs";

const newId = (now = Date.now()) => now + "-" + randomUUID();

async function setup(t) {
  const dir = await mkdtemp(join(tmpdir(), "cd-bridge-"));
  const dispatcherToken = randomBytes(32).toString("hex");
  const workerToken = randomBytes(32).toString("hex");
  const dbPath = join(dir, "test.sqlite");
  let now = Date.now();
  const options = { dbPath, dispatcherToken, workerToken, clock: () => now };
  let queue;
  let url;
  async function start() {
    queue = createQueue(options).listen(0, "127.0.0.1");
    await once(queue, "listening");
    url = "http://127.0.0.1:" + queue.address().port;
  }
  async function stop() {
    if (queue?.listening) await new Promise((resolve, reject) => {
      queue.close((error) => error ? reject(error) : resolve());
    });
  }
  await start();
  t.after(async () => { await stop(); await rm(dir, { recursive: true, force: true }); });
  const api = (path, body, credential = dispatcherToken) => fetch(url + path, {
    method: body === undefined ? "GET" : "POST", redirect: "error",
    headers: { authorization: "Bearer " + credential, "content-type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { dir, dispatcherToken, workerToken, api, newId: () => newId(now), now: (delta) => { now += delta; },
    poll: (socketPath, connect) => workerPoll({ queueUrl: url, workerToken, socketPath, connect }),
    restart: async () => { await stop(); await start(); } };
}

test("browser queue -> outbound poll -> exact broker RPC -> aggregate result only", async (t) => {
  const context = await setup(t);
  const socketPath = join(context.dir, "fake.sock");
  const unix = process.env.BRIDGE_TEST_UNIX === "1";
  const rpc = [];
  const broker = createServer((socket) => {
    let line = "";
    socket.setEncoding("utf8");
    socket.on("data", (chunk) => {
      line += chunk;
      if (!line.includes("\n")) return;
      rpc.push(JSON.parse(line));
      socket.end(JSON.stringify({ type: "response", id: 1, ok: true, result: {
        schemaVersion: 1, generatedAt: "2026-12-17T23:00:00.000Z",
        workers: [{ lifecycle: { terminal: false }, taskSummary: "private task", sessionId: "private id" },
          { lifecycle: { terminal: true }, budget: { private: true } }],
      } }) + "\n");
    });
  }).listen(...(unix ? [socketPath] : [0, "127.0.0.1"]));
  await once(broker, "listening");
  t.after(() => new Promise((resolve) => broker.close(resolve)));

  const page = await context.api("/");
  assert.match(page.headers.get("content-security-policy"), /frame-ancestors 'none'/);
  assert.match(await page.text(), /New status request/);
  assert.match(await (await context.api("/browser.mjs")).text(), /crypto.randomUUID/);
  const id = newId();
  const enqueued = await Promise.all([context.api("/v1/jobs", { id }), context.api("/v1/jobs", { id })]);
  assert.deepEqual(await enqueued[0].json(), await enqueued[1].json());
  assert.equal((await (await context.api("/v1/jobs/" + id)).json()).state, "queued");

  // The same framed stream can run in a sandbox that only permits TCP loopback.
  const connect = unix ? undefined : (path) => {
    assert.equal(path, socketPath);
    return createConnection(broker.address().port, "127.0.0.1");
  };
  const poll = context.poll(socketPath, connect);
  assert.deepEqual((await Promise.all([poll(), poll()])).sort(), [false, true]);
  assert.deepEqual(rpc, [{
    type: "request", id: 1, method: "local.worker.v1.snapshot", params: { schemaVersion: 1 },
  }]);
  await context.restart();
  const response = await context.api("/v1/jobs/" + id);
  assert.equal(response.headers.get("cache-control"), "no-store");
  const result = await response.json();
  assert.equal(result.state, "complete");
  assert.deepEqual(result.result, { status: "ok", nonterminal: 1, terminal: 1, observedAt: "2026-12-17T23:00:00.000Z" });
  assert.equal((await (await context.api("/v1/jobs", { id })).json()).state, "complete");
  assert.equal(await context.poll(socketPath, connect)(), false);
});

test("roles are separate; no URL, prompt, or arbitrary fields can become work or results", async (t) => {
  const { api, workerToken } = await setup(t);
  const id = newId();
  assert.equal((await api("/v1/jobs", { id }, workerToken)).status, 401);
  assert.equal((await api("/v1/claim", {})).status, 401);
  assert.equal((await api("/v1/jobs", { id }, "incorrect")).status, 401);
  assert.equal((await api("/v1/jobs", { id, prompt: "ignored" })).status, 400);
  assert.equal((await api("/v1/jobs", { id: id + "\n" })).status, 400);
  assert.equal((await api("/v1/jobs", { id })).status, 200);
  assert.equal((await api("/v1/jobs/" + id, undefined, workerToken)).status, 401);
  const { job } = await (await api("/v1/claim", {}, workerToken)).json();
  assert.equal((await api("/v1/complete", { id, claimToken: job.claimToken,
    result: { status: "broker-unavailable", extra: "private" } }, workerToken)).status, 400);
  assert.equal((await api("/v1/complete", { id, claimToken: randomBytes(32).toString("hex"),
    result: { status: "broker-unavailable" } }, workerToken)).status, 409);
  assert.throws(() => workerPoll({ queueUrl: "http://example.test", workerToken, socketPath: "/tmp/fake.sock" }), /HTTPS/);
});

test("pending and abandoned claims expire, never silently rerun", async (t) => {
  const { api, now, workerToken, restart, newId } = await setup(t);
  const pending = newId();
  await api("/v1/jobs", { id: pending });
  now(600_001);
  assert.equal((await (await api("/v1/jobs/" + pending)).json()).state, "expired");
  const running = newId();
  await api("/v1/jobs", { id: running });
  const { job } = await (await api("/v1/claim", {}, workerToken)).json();
  assert.equal(job.id, running);
  await restart();
  assert.equal((await (await api("/v1/jobs/" + running)).json()).state, "running");
  now(30_001);
  assert.deepEqual(await (await api("/v1/claim", {}, workerToken)).json(), { job: null });
  assert.equal((await (await api("/v1/jobs/" + running)).json()).state, "expired");
  assert.equal((await api("/v1/complete", { id: running, claimToken: job.claimToken,
    result: { status: "broker-unavailable" } }, workerToken)).status, 409);
});

test("an absent broker is a result, not a fake successful observation", async (t) => {
  const { dir, api, poll } = await setup(t);
  const id = newId();
  await api("/v1/jobs", { id });
  assert.equal(await poll(join(dir, "absent.sock"))(), true);
  assert.deepEqual((await (await api("/v1/jobs/" + id)).json()).result, { status: "broker-unavailable" });
});

test("browser logic uses the same ID after an ambiguous response and stores only that ID", async (t) => {
  const { dir, api, dispatcherToken, poll } = await setup(t);
  const elements = new Map(["token", "submit", "retry", "refresh", "id", "status"].map((id) =>
    ["#" + id, { addEventListener(_type, handler) { this.click = handler; } }]));
  elements.get("#token").value = dispatcherToken;
  const store = new Map();
  let first = true;
  const js = await (await api("/browser.mjs")).text();
  runInNewContext(js, {
    document: { querySelector: (key) => elements.get(key) },
    sessionStorage: { getItem: (key) => store.get(key) ?? null, setItem: (key, value) => store.set(key, value) },
    crypto: { randomUUID }, TypeError, AbortSignal,
    fetch: async (path, options) => {
      assert.equal(options.credentials, "omit");
      assert.equal(options.redirect, "error");
      const credential = options.headers.authorization.slice("Bearer ".length);
      const response = await api(path, options.body ? JSON.parse(options.body) : undefined, credential);
      if (first) {
        first = false;
        await response.text();
        throw new TypeError("response lost after commit");
      }
      return response;
    },
  });
  const submit = elements.get("#submit");
  await submit.click();
  const id = elements.get("#id").textContent;
  assert.match(elements.get("#status").textContent, /same request ID/);
  assert.deepEqual([...store.values()], [id]);
  assert.equal(submit.disabled, true);
  assert.equal(elements.get("#retry").disabled, false);
  await elements.get("#retry").click();
  assert.equal(elements.get("#id").textContent, id);
  assert.match(elements.get("#status").textContent, /^Queued/);
  assert.equal(elements.get("#retry").disabled, true);
  assert.equal(await poll(join(dir, "absent.sock"))(), true);
  assert.equal(await poll(join(dir, "absent.sock"))(), false);
  await elements.get("#refresh").click();
  assert.match(elements.get("#status").textContent, /snapshot was unavailable/);
});

test("a pruned request cannot be enqueued again but a new ID can", async (t) => {
  const { api, now, newId, workerToken } = await setup(t);
  const old = newId();
  assert.equal((await api("/v1/jobs", { id: old })).status, 200);
  now(24 * 60 * 60_000 + 1);
  assert.equal((await api("/v1/jobs/" + old)).status, 404);
  const stale = await api("/v1/jobs", { id: old });
  assert.equal(stale.status, 410);
  assert.deepEqual(await stale.json(), { error: "request-id-expired" });
  assert.deepEqual(await (await api("/v1/claim", {}, workerToken)).json(), { job: null });
  const fresh = newId();
  assert.equal((await api("/v1/jobs", { id: fresh })).status, 200);
  assert.equal((await (await api("/v1/claim", {}, workerToken)).json()).job.id, fresh);
});
