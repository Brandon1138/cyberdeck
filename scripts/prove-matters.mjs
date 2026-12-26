// Local acceptance for matters. A real debug broker, a real private socket, scripted agents on
// real terminals, and the real MCP handler. Never uses an installed broker, a model or the network.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { createConnection } from "node:net";
import { chmodSync, copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync,
  realpathSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { after, before, test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { register } from "tsx/esm/api";

const unregister = register();
const { handleMcpRequest } = await import("../src/mcp/server.ts");
await unregister();
const target = resolve(process.env.CARGO_TARGET_DIR ?? fileURLToPath(new URL("../native/target", import.meta.url)));
const root = realpathSync(mkdtempSync("/tmp/cd-matter-"));
const at = (...path) => join(root, ...path);
const socket = at("broker.sock"), clock = at("clock"), alive = at("alive");
const env = { HOME: at("home"), CODEX_HOME: at("home/.codex"), PATH: at("bin"), TMPDIR: root,
  XDG_STATE_HOME: at("state"), CYBERDECK_BROKER_SOCKET: socket, CYBERDECK_TEST_MATTER_CLOCK: clock, LANG: "C" };
/** One request per connection, with the broker's own error code and message. */
function rpc(method, params, timeout) {
  return new Promise((done, fail) => {
    const client = createConnection(socket);
    let body = "";
    client.setTimeout(timeout, () => client.destroy(new Error(method + " timed out")));
    client.on("error", fail).on("close", () => fail(new Error(method + " was cut off")));
    client.on("connect", () => client.write(JSON.stringify({ type: "request", id: 1, method, params }) + "\n"));
    client.on("data", chunk => {
      body += chunk;
      if (!body.includes("\n")) return;
      const reply = JSON.parse(body.slice(0, body.indexOf("\n")));
      client.destroy();
      if (reply.ok) done(reply.result);
      else fail(Object.assign(new Error(`${method}: ${reply.error.message}`), { code: reply.error.code }));
    });
  });
}
let broker, closed, orcs = {};

async function until(what, check, seconds = 25) {
  for (const end = Date.now() + seconds * 1000; Date.now() < end; await delay(60)) {
    const value = await check();
    if (value) return value;
  }
  const seen = existsSync(at("inbox")) ? readFileSync(at("inbox"), "utf8") : "";
  const waiting = await Promise.all(Object.values(orcs).map(orc => tool(orc, "read", {}).catch(String)));
  throw new Error(`${what} never happened.\nInbox:\n${seen}\nMatters:\n${JSON.stringify(waiting, null, 1)}`);
}
async function start() {
  broker = spawn(at("dist/native/cyberdeck-broker"), ["--socket-path", socket, "--state-dir", at("state")],
    { cwd: root, env, stdio: "ignore" });
  closed = once(broker, "exit");
  await until("private broker start", async () =>
    existsSync(socket) && (await rpc("broker.status", {}, 2000).catch(() => undefined))?.pid === broker.pid);
}
/** Only ever signals the process this script started. */
async function kill(signal) {
  if (broker.exitCode === null && !broker.signalCode) broker.kill(signal);
  await closed;
}
const inbox = actor => (existsSync(at("inbox")) ? readFileSync(at("inbox"), "utf8") : "").trim().split("\n")
  .filter(Boolean).map(line => JSON.parse(line)).filter(row => row.actor === actor && row.text.startsWith("[cyberdeck matter]")).map(row => row.text);
const hears = (actor, words, from = 0) =>
  until(`a message with "${words}"`, () => inbox(actor).slice(from).find(text => text.includes(words)));
const set = (name, on = true) => on ? writeFileSync(at(name), "") : unlinkSync(at(name));

/** What an agent's own MCP server does, bound to the session it was launched for. */
async function tool(actorSessionId, verb, args) {
  const reply = await handleMcpRequest({ identity: { actorSessionId }, transport: { request: (m, p) => rpc(m, p, 15000) } },
    { jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: `cyberdeck_matter_${verb}`, arguments: args } });
  const value = JSON.parse(reply.result.content[0].text);
  if (reply.result.isError) throw Object.assign(new Error(value.error.message), { code: value.error.code });
  return value;
}
const opened = (by, to, closesWhen, extra = {}) => tool(by, "open",
  { requestId: crypto.randomUUID(), to, subject: "Parser ownership", text: "Which branch has the parser?", closesWhen, ...extra });
const post = (by, matterId, act, args = {}, requestId = crypto.randomUUID()) => tool(by, "post", { matterId, requestId, act, ...args });
const refused = (code, work) => assert.rejects(work, error => error.code === code || assert.fail(`${error.code}: ${error.message}`));

before(async () => {
  for (const dir of ["home/.codex", "state", "bin", "work", "dist/native"]) mkdirSync(at(dir), { recursive: true, mode: 0o700 });
  const artifact = join(target, "debug/cyberdeck-broker");
  assert.ok(existsSync(artifact) && lstatSync(artifact).isFile(), "Build the native debug broker first");
  copyFileSync(artifact, at("dist/native/cyberdeck-broker"));
  chmodSync(at("dist/native/cyberdeck-broker"), 0o700);
  writeFileSync(at("home/.codex/auth.json"), "{}", { mode: 0o600 });
  set("alive");
  const provider = readFileSync(new URL("./matter-fixture-provider.cjs", import.meta.url));
  for (const name of ["codex", "node"]) {
    writeFileSync(at("bin", name), Buffer.concat([Buffer.from("#!" + process.execPath + "\n"), provider]), { mode: 0o700, flag: "wx" });
  }
  await start();
  const plan = { provider: "codex", model: "gpt-5.6-sol", effort: "high", cwd: at("work"), approvalMode: "prompt", scope: "fleet" };
  await rpc("orchestrator.ensure", plan, 20000);
  await rpc("orchestrator.peerCreate", { cwd: plan.cwd, scope: "fleet", enabled: true }, 20000);
  for (const name of ["Alpha", "Beta", "Gamma", "Delta"]) {
    const { session } = await rpc("orchestrator.create", { ...plan, mutationId: crypto.randomUUID() }, 45000);
    orcs[name] = session.id;
  }
});
after(async () => {
  if (existsSync(alive)) unlinkSync(alive);
  if (broker) await kill("SIGTERM");
  rmSync(root, { recursive: true, force: true });
});

test("a message reaches a busy Orc across a broker crash, once, and its answer comes back once", async () => {
  const { Alpha, Beta } = orcs;
  set("busy-" + Beta);
  await delay(400);
  const { matterId } = await opened(Alpha, [Beta], "answered");
  await until("the message to wait its turn", async () =>
    (await tool(Alpha, "read", { matterId })).deliveries[0]?.state === "waiting");
  assert.deepEqual(inbox(Beta), []);
  await kill("SIGKILL");
  set("busy-" + Beta, false);
  await start();
  for (const sessionId of Object.values(orcs)) await rpc("session.resume", { sessionId }, 30000);
  const text = await hears(Beta, "seat 0 needs your answer (ask 0)");
  assert.match(text, /Which branch has the parser\?/);
  // The agent retries its answer as if the first reply had been lost.
  const answer = { text: "parser-v2" };
  const first = await post(Beta, matterId, "answer", answer, "a1");
  assert.deepEqual(await post(Beta, matterId, "answer", answer, "a1"), first);
  assert.equal(first.outcome.outcome, "acknowledged");
  assert.match(await hears(Alpha, "seat 1 answered (ask 0)"), /parser-v2/);
  await delay(6000); // One more full delivery pass.
  assert.equal(inbox(Beta).length, 1);
  assert.equal(inbox(Alpha).length, 1);
});

test("two Orcs settle a problem, and only on the text both accepted", async () => {
  const { Alpha, Gamma } = orcs;
  const seen = inbox(Alpha).length;
  const { matterId } = await opened(Alpha, [Gamma], "agreed");
  await hears(Gamma, "needs your answer (ask 0)");
  await post(Gamma, matterId, "propose", { text: "Split the parser" });
  await hears(Alpha, "seat 1 proposes revision 1", seen);
  await post(Alpha, matterId, "object", { revision: 1, text: "One caller" });
  await hears(Gamma, "seat 0 objects: One caller");
  await post(Gamma, matterId, "propose", { text: "Leave the parser alone" });
  await refused("MATTER_REVISION_STALE", post(Alpha, matterId, "accept", { revision: 1 }));
  // An outsider cannot vote, whatever it claims about itself.
  await refused("MATTER_NOT_FOUND", tool(orcs.Delta, "post",
    { matterId, requestId: "x", act: "accept", revision: 2, actorSessionId: Alpha }));
  await refused("INVALID_REQUEST", post(Alpha, matterId, "accept", { revision: 2, text: "if renamed" }));
  const done = await post(Alpha, matterId, "accept", { revision: 2 });
  assert.deepEqual(done.outcome, { outcome: "agreed", revision: 2 });
  assert.match(await hears(Gamma, "agreed on revision 2"), /Leave the parser alone/);
});

test("Strigoi takes part like anyone else", async () => {
  await rpc("strigoi.configure", { cwd: at("work"), provider: "codex", model: "gpt-5.6-sol", mutationId: crypto.randomUUID() }, 20000);
  const strigoi = await until("Strigoi ownership", async () => {
    const s = await rpc("strigoi.inspect", {}, 10000);
    return s.ownership === "owned" && s.runtime?.id;
  });
  const seen = inbox(orcs.Alpha).length;
  const { matterId } = await opened(orcs.Alpha, ["strigoi"], "answered");
  await hears(strigoi, "needs your answer (ask 0)");
  await post(strigoi, matterId, "answer", { text: "Mine" });
  assert.match(await hears(orcs.Alpha, "Strigoi answered", seen), /Mine/);
});

test("silence is reminded once and then ends; a dead session is reported to the sender", async () => {
  const { Alpha, Beta, Delta } = orcs;
  const seen = inbox(Alpha).length, told = inbox(Beta).length;
  const silent = await opened(Alpha, [Beta], "agreed", { deadlineMinutes: 10 });
  const lost = await opened(Alpha, [Delta], "answered", { deadlineMinutes: 600 });
  await hears(Beta, "needs your answer (ask 0)", told);
  await hears(Delta, "needs your answer (ask 0)");
  set("die-" + Delta);
  await until("Delta's exit", async () => (await rpc("session.list", {}, 5000)).find(s => s.id === Delta)?.executionState !== "active");
  await refused("MATTER_PARTICIPANT_UNAVAILABLE", opened(Alpha, [Delta], "answered"));
  await delay(6000); // The broker has to notice the absence before time can pass.
  writeFileSync(clock, String(5.5 * 60_000));
  await hears(Beta, "Reminder, half the time is gone", told);
  await hears(Alpha, "A participant's session ended", seen);
  assert.equal((await tool(Alpha, "read", { matterId: lost.matterId })).outcome.cause, "seat-lost");
  writeFileSync(clock, String(11 * 60_000));
  await refused("MATTER_OVERDUE", post(Beta, silent.matterId, "answer", { text: "Too late" }))
    .catch(error => { if (!/MATTER_CLOSED/.test(error.message)) throw error; });
  await hears(Alpha, "The deadline passed", seen);
  assert.equal(inbox(Beta).slice(told).filter(text => text.includes("Reminder")).length, 1);
});
