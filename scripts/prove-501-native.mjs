// Opt-in local acceptance. Run against a debug build, never an installed broker.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { chmodSync, copyFileSync, existsSync, lstatSync, mkdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { command, fixture, launch } from "../contrib/workspace-operator/pilot-acceptance-fixture.mjs";
import { brokerRpc } from "../contrib/workspace-operator/operator.mjs";
import { brokerDeck } from "../contrib/workspace-operator/pilot-broker.mjs";

const checkout = fileURLToPath(new URL("../", import.meta.url));
const target = resolve(process.env.CARGO_TARGET_DIR ?? join(checkout, "native/target"));
async function localBroker(t, root) {
  const path = join(root, "broker.sock");
  const bin = join(root, "bin");
  const state = join(root, "state");
  const home = join(root, "home");
  const codex = join(home, ".codex");
  const exe = join(root, "dist/native/cyberdeck-broker");
  const alive = join(root, "fixture-live");
  assert.ok(Buffer.byteLength(path) < 103, "Use a shorter TMPDIR for the test socket");
  for (const dir of [home, codex, state, bin, join(root, "dist/native")]) {
    mkdirSync(dir, { recursive: true, mode: 0o700 });
  }
  const artifact = join(target, "debug/cyberdeck-broker");
  assert.ok(lstatSync(artifact).isFile(), "Build the native debug broker first");
  copyFileSync(artifact, exe);
  chmodSync(exe, 0o700);
  writeFileSync(join(codex, "auth.json"), "{}", { mode: 0o600 });
  writeFileSync(alive, "", { flag: "wx" });
  const provider = readFileSync(new URL("./501-fixture-provider.cjs", import.meta.url));
  assert.doesNotMatch(process.execPath, /\s/);
  for (const name of ["codex", "node"]) {
    writeFileSync(join(bin, name), Buffer.concat([Buffer.from("#!" + process.execPath + "\n"), provider]),
      { mode: 0o700, flag: "wx" });
  }
  const env = {
    HOME: home, CODEX_HOME: codex, PATH: bin, TMPDIR: root, XDG_STATE_HOME: state,
    CYBERDECK_BROKER_SOCKET: path, LANG: "C",
  };
  const child = spawn(exe, ["--socket-path", path, "--state-dir", state], { cwd: root, env, stdio: "ignore" });
  const closed = once(child, "exit");
  const rpc = brokerRpc(path);
  const deck = brokerDeck(path);
  let verified = false;
  t.after(async () => {
    if (verified && child.exitCode === null && !child.signalCode) {
      const status = await rpc("broker.status", {}, 3000).catch(() => undefined);
      if (status?.pid === child.pid) await rpc("broker.shutdown", {}, 5000).catch(() => {});
    }
    if (existsSync(alive)) unlinkSync(alive);
    await Promise.race([closed, delay(2500, undefined, { ref: false })]);
    if (child.exitCode === null && !child.signalCode) child.kill("SIGTERM");
    await closed;
  });
  for (let i = 0; i < 250 && !existsSync(path) && child.exitCode === null; i++) await delay(50);
  assert.ok(existsSync(path) && lstatSync(path).isSocket(), "Disposable broker did not open its test socket");
  const status = await rpc("broker.status", {}, 5000);
  assert.ok(status.healthy && status.pid === child.pid);
  verified = true;
  assert.deepEqual(await deck.rows(), []);
  const cwd = join(root, "work");
  assert.equal(await deck.peerEnabled(cwd), false);
  const primary = await rpc("orchestrator.ensure", {
    provider: "codex", model: "gpt-5.6-sol", effort: "high", cwd, approvalMode: "prompt", scope: "fleet",
  }, 15000);
  assert.equal(primary.created, true);
  // The isolated primary supplies the initial grant. The relay can only read it.
  assert.equal(await deck.peerEnabled(cwd), true);
  return { path, deck, deliveries: () => readFileSync(join(root, "deliveries"), "utf8").trim().split("\n") };
}

async function verifyReply(x, task) {
  for (let n = 0; n < 30 && ["ready", "started", "sending", "forwarded"].includes(x.last(task)?.status); n++) {
    await delay(200);
    x.advance(200);
    await x.tick();
    if (x.last(task)?.status === "forwarded" && n === 0) await x.reopen();
  }
  assert.equal(x.last(task)?.status, "reply", JSON.stringify(x.last(task)));
  assert.equal(x.last(task).text, "Echo " + task.id);
  assert.equal(x.broker.deliveries().filter(id => id === task.id).length, 1);
}

test("paired operator decisions reach the native broker and receive real PTY fixture replies", async t => {
  const x = await fixture(t, { makeBroker: localBroker });
  const launched = new Set();
  for (const [action, channel, target] of [
    ["start-worker", "text", "research"], ["start-orc", "voice-transcript", "lead"],
    ["start-worker", "voice-transcript", "review"], ["start-orc", "text", "build"],
  ]) {
    const first = launch(action, target, { approval: "paired", conversationId: crypto.randomUUID() });
    first.text = "pilot-echo(" + first.id + ")";
    await x.tick(first);
    assert.equal(x.last(first)?.status, "approval", JSON.stringify(x.last(first)));
    const yes = x.decide(first, "Yes.", channel);
    await x.tick({ ...yes, id: crypto.randomUUID(), channel: channel === "text" ? "voice-transcript" : "text" });
    assert.equal((await x.broker.deck.rows()).length, 1 + launched.size);
    await x.reopen();
    await x.tick(yes);
    await verifyReply(x, first);
    const query = command("status", { target });
    await x.tick(query);
    const pinned = JSON.parse(x.last(query).text);
    const row = (await x.broker.deck.rows()).find(s => s.id === pinned.sessionId);
    assert.equal(row?.kind, action === "start-worker" ? "worker" : "orchestrator");
    assert.equal(row.generation, pinned.generation);
    assert.equal(row.cwd, join(x.work, first.id));
    launched.add(row.id);
    await x.reopen();
    await x.tick(yes);
    const followup = command("message", { target, inReplyTo: first.id, handle: pinned.handle });
    followup.text = "pilot-echo(" + followup.id + ")";
    await x.tick(followup);
    await verifyReply(x, followup);
    const lookup = command("result", { requestId: followup.id });
    await x.tick(lookup);
    const result = JSON.parse(x.last(lookup).text);
    assert.deepEqual([result.sessionId, result.status, result.text], [row.id, "reply", "Echo " + followup.id]);
    assert.equal((await x.broker.deck.rows()).length, 1 + launched.size);
  }
  assert.equal(launched.size, 4);
  assert.equal(x.broker.deliveries().length, 8);
  assert.deepEqual(x.cli, []);
});
