// Opt-in, disposable acceptance test. No input state, backup path or operator credentials.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import {
  chmodSync, copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readlinkSync,
  realpathSync, renameSync, rmSync, symlinkSync, truncateSync, writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { register } from "tsx/esm/api";
import { brokerRpc } from "../contrib/workspace-operator/operator.mjs";

const unregister = register();
const { WorkerCoordinationStore } = await import("../src/persistence/worker-coordination-store.ts");
await unregister();

const target = process.env.CARGO_TARGET_DIR ?? fileURLToPath(new URL("../native/target", import.meta.url));
const artifact = resolve(target, "debug/cyberdeck-broker");
const fixture = name => readFileSync(new URL("../native/broker/tests/oracles/p2-coord/" + name, import.meta.url));
const history = "worker-coordination-v1.jsonl";
const bindings = "bindings.jsonl";
const guard = "coordination-sqlite.guard";
const file = (state, name) => join(state, "orchestration", name);
const journal = state => file(state, history);
const database = state => join(journal(state), "store.sqlite");
const digest = bytes => createHash("sha256").update(bytes).digest("hex");
const put = (path, bytes, mode = 0o600) => writeFileSync(path, bytes, { mode, flag: "wx", flush: true });
const selectedError = { code: "SCHEMA_VERSION_UNSUPPORTED" };

function seed(state, bytes, actors) {
  mkdirSync(join(state, "orchestration"), { recursive: true, mode: 0o700 });
  put(journal(state), bytes);
  put(file(state, bindings), actors);
}

// Independent offline oracle. Collect the ordered bytes before asking the native
// CLI for its export. This never opens a running database or changes a selector.
function orderedBytes(state) {
  const db = new DatabaseSync(database(state), { readOnly: true });
  try {
    const rows = db.prepare("SELECT seq, line FROM history ORDER BY seq").all();
    assert.equal(rows.length, db.prepare("SELECT seq FROM metadata WHERE singleton=1").get().seq);
    return Buffer.concat(rows.flatMap(({ seq, line }, i) => {
      assert.equal(seq, i + 1);
      return [line, Buffer.from("\n")];
    }));
  } finally { db.close(); }
}

// The expected digests are retained by the test process outside every backup.
// v1 replay alone cannot detect a lost whole line, a torn tail or a stale but
// otherwise valid export. Validate before creating *any* replacement state.
function restore(bundle, destination, expected) {
  const directory = lstatSync(bundle);
  assert.ok(directory.isDirectory() && directory.uid === process.getuid() && (directory.mode & 0o7777) === 0o500);
  const read = name => {
    const path = join(bundle, name);
    const metadata = lstatSync(path);
    assert.ok(metadata.isFile() && metadata.nlink === 1 && metadata.uid === process.getuid()
      && (metadata.mode & 0o7777) === 0o400);
    const bytes = readFileSync(path);
    assert.equal(digest(bytes), expected[name], "Backup differs from the pinned cut");
    return bytes;
  };
  seed(destination, read(history), read(bindings));
}

test("restore a sealed coordination export to a new authority and replay its acknowledged writes", async t => {
  const root = realpathSync(mkdtempSync("/tmp/cd-backup-"));
  const home = join(root, "home"), bin = join(root, "bin"), binary = join(root, "broker");
  const bundles = [];
  t.after(() => {
    for (const dir of bundles) chmodSync(dir, 0o700);
    rmSync(root, { recursive: true, force: true });
  });
  for (const path of [home, bin]) mkdirSync(path, { mode: 0o700 });
  assert.ok(lstatSync(artifact).isFile());
  copyFileSync(artifact, binary);
  chmodSync(binary, 0o700);
  const env = { HOME: home, TMPDIR: root, XDG_STATE_HOME: home, PATH: bin, LANG: "C" };
  const offline = (state, action, refuse = false) => {
    const result = spawnSync(binary, ["--state-dir", state, "--coordination-store", action],
      { cwd: root, env, encoding: "utf8", timeout: 30_000 });
    assert.ifError(result.error);
    assert.equal(result.status, refuse ? 1 : 0, action + " " + result.stderr);
    return result.stderr;
  };
  const run = async (state, inspect) => {
    const socket = join(state, "test.sock");
    assert.ok(!existsSync(socket));
    const child = spawn(binary, ["--socket-path", socket, "--state-dir", state], { env, cwd: root, stdio: "ignore" });
    const closed = once(child, "exit");
    const request = brokerRpc(socket);
    const rpc = (method, params = {}) => request(method, params, 10_000);
    try {
      for (let i = 0; i < 300 && !existsSync(socket) && child.exitCode === null; i++) await sleep(50);
      assert.ok(lstatSync(socket).isSocket());
      const status = await rpc("broker.status");
      assert.ok(status.healthy && status.pid === child.pid);
      await inspect(rpc);
      await rpc("broker.shutdown");
      for (let i = 0; i < 300 && child.exitCode === null; i++) await sleep(50);
      assert.equal(child.exitCode, 0);
    } finally {
      if (child.exitCode === null && !child.signalCode) child.kill("SIGTERM");
      await closed;
    }
    offline(state, "verify");
  };

  // Same authorized peer, pending handoffs and historical prefix as the
  // native socket oracle. No model, provider or resident is configured.
  const requests = JSON.parse(fixture("cases.json")).steps.filter(s => s.params?.acknowledgeHandoffIds);
  const first = requests[0], second = requests.find(s => s.lines === first.lines + 1);
  const seedBytes = Buffer.from(fixture("journal.jsonl").toString().split("\n").slice(0, first.lines - 1).join("\n") + "\n");
  const actors = fixture(bindings);
  const lease = { actorSessionId: first.params.actorSessionId, workerId: "33333333-3333-4333-8333-333333333333",
    scope: "worker", action: "acquire", reason: "recover", mutationId: "backup-rehearsal" };
  const acknowledge = async (rpc, { params }) => {
    const page = await rpc("agent.worker.events", params);
    assert.deepEqual(page.acknowledgedHandoffIds, params.acknowledgeHandoffIds);
  };
  let response;
  const retry = async (rpc, request = lease, original = response) => {
    assert.deepEqual(await rpc("agent.lease.control", request), { ...original, idempotentReplay: true });
    // Lease receipts compare the operation. Reason text is not part of the retry key.
    await assert.rejects(rpc("agent.lease.control", { ...request, action: "adopt" }), { brokerCode: "MUTATION_ID_COLLISION" });
  };

  const source = join(root, "source");
  seed(source, seedBytes, actors);
  offline(source, "activate");
  await run(source, async rpc => {
    await acknowledge(rpc, first);
    response = await rpc("agent.lease.control", lease);
    assert.equal(response.idempotentReplay, false);
    await retry(rpc);
  });
  const stale = orderedBytes(source);
  await run(source, async rpc => {
    await retry(rpc);
    await acknowledge(rpc, first);
    await acknowledge(rpc, second);
  });
  const exact = orderedBytes(source);
  assert.deepEqual(stale.subarray(0, seedBytes.length), seedBytes);
  assert.deepEqual(exact.subarray(0, stale.length), stale);
  assert.ok(exact.length > stale.length && stale.length > seedBytes.length);
  const rows = exact.toString().trimEnd().split("\n").map(line => JSON.parse(line));
  assert.equal(rows.flatMap(row => row.receipts).filter(r => r.mutationId === lease.mutationId).length, 1);
  for (const { params } of [first, second]) {
    assert.equal(rows.flatMap(row => row.handoffs).filter(h =>
      h.handoffId === params.acknowledgeHandoffIds[0] && h.state === "acknowledged").length, 1);
  }

  // A physically copied SQLite database must fail its inode fence. Retain
  // the original selector, guard and stale source file, without rebinding.
  const copied = join(root, "copied");
  const targetName = readlinkSync(journal(source));
  assert.match(targetName, /^coordination-sqlite-[a-f0-9-]{36}\/\.$/);
  mkdirSync(file(copied, targetName), { recursive: true, mode: 0o700 });
  symlinkSync(targetName, journal(copied));
  put(file(copied, guard), readFileSync(file(source, guard)));
  put(database(copied), readFileSync(database(source)));
  put(join(journal(copied), "source.jsonl"), readFileSync(join(journal(source), "source.jsonl")));
  assert.notEqual(lstatSync(database(copied), { bigint: true }).ino, lstatSync(database(source), { bigint: true }).ino);
  const refuse = async state => {
    const marker = readFileSync(file(state, guard));
    for (const action of ["verify", "recover", "downgrade", "activate"]) offline(state, action, true);
    const socket = join(state, "test.sock");
    const launch = spawnSync(binary, ["--socket-path", socket, "--state-dir", state],
      { env, cwd: root, encoding: "utf8", timeout: 10_000 });
    assert.ifError(launch.error);
    assert.equal(launch.status, 1, launch.stderr);
    assert.ok(!existsSync(socket));
    assert.deepEqual(readFileSync(file(state, guard)), marker);
    const store = new WorkerCoordinationStore(state);
    await assert.rejects(store.load(), selectedError);
    await assert.rejects(store.append({}), selectedError);
  };
  assert.match(offline(copied, "verify", true), /selection requires offline verification/);
  await refuse(copied);
  assert.equal(readlinkSync(journal(copied)), targetName);

  const pinned = Object.freeze({ [history]: digest(exact), [bindings]: digest(actors) });
  offline(source, "downgrade");
  offline(source, "verify");
  const exported = readFileSync(journal(source));
  assert.deepEqual(exported, exact);
  assert.deepEqual(readFileSync(file(source, bindings)), actors);
  const projection = await new WorkerCoordinationStore(source).load();
  const seal = (name, bytes, bindingBytes = actors) => {
    const dir = join(root, name);
    mkdirSync(dir, { mode: 0o700 });
    put(join(dir, history), bytes, 0o400);
    put(join(dir, bindings), bindingBytes, 0o400);
    chmodSync(dir, 0o500);
    bundles.push(dir);
    return dir;
  };
  const backup = seal("backup", exported, readFileSync(file(source, bindings)));
  renameSync(source, join(root, "retired-source"));
  const changed = Buffer.from(exact.toString().replace("Then publish.", "Then deliver."));
  assert.ok(!changed.equals(exact) && changed.length === exact.length);
  for (const bundle of [
    seal("partial", exact.subarray(0, -1)), seal("old", stale), seal("pre-import", seedBytes),
    seal("edited", changed), seal("malformed", Buffer.from("{bad}\n")), seal("wrong-bindings", exact, Buffer.alloc(0)),
  ]) {
    const invalid = join(root, "invalid");
    assert.throws(() => restore(bundle, invalid, pinned), /differs from the pinned cut/);
    assert.ok(!existsSync(invalid));
  }

  // Damage only new, disposable selections. Neither the launcher nor recover
  // may auto-promote a retained JSONL copy when the selected store is bad.
  for (const fault of ["truncated", "bad-header", "changed-history", "stale-v1"]) {
    const broken = join(root, fault);
    restore(backup, broken, pinned);
    offline(broken, "activate");
    const identity = lstatSync(database(broken), { bigint: true }).ino;
    if (fault === "stale-v1") {
      put(join(broken, "prior"), stale);
      renameSync(join(broken, "prior"), journal(broken));
      assert.match(offline(broken, "recover", true), /committed history disagree/);
    } else if (fault === "truncated") truncateSync(database(broken), 4096);
    else {
      const bytes = readFileSync(database(broken));
      if (fault === "bad-header") bytes[0] ^= 1;
      else {
        const offset = bytes.indexOf("Then publish.");
        assert.ok(offset > 0);
        bytes.write("Then deliver.", offset);
      }
      writeFileSync(database(broken), bytes);
    }
    if (fault !== "stale-v1") assert.equal(lstatSync(database(broken), { bigint: true }).ino, identity);
    await refuse(broken);
    if (fault === "stale-v1") assert.deepEqual(readFileSync(journal(broken)), stale);
    else assert.ok(lstatSync(journal(broken)).isSymbolicLink());
  }

  const restored = join(root, "restored");
  restore(backup, restored, pinned);
  offline(restored, "verify");
  const store = new WorkerCoordinationStore(restored);
  assert.deepEqual(await store.load(), projection);
  offline(restored, "activate");
  await assert.rejects(store.load(), selectedError);
  await run(restored, async rpc => {
    await retry(rpc);
    await acknowledge(rpc, first);
    await acknowledge(rpc, second);
  });
  assert.deepEqual(orderedBytes(restored), exact);
  offline(restored, "downgrade");
  offline(restored, "verify");
  assert.deepEqual(readFileSync(journal(restored)), exact);
  assert.deepEqual(await store.load(), projection);

  // A restored authority must also admit a new durable mutation, then
  // recognize both imported and native receipts on the next process start.
  const fresh = { ...lease, mutationId: "after-restore" };
  let committed;
  offline(restored, "activate");
  await run(restored, async rpc => {
    committed = await rpc("agent.lease.control", fresh);
    assert.equal(committed.idempotentReplay, false);
    await retry(rpc, fresh, committed);
    await retry(rpc);
  });
  const written = orderedBytes(restored);
  assert.ok(written.length > exact.length);
  assert.deepEqual(written.subarray(0, exact.length), exact);
  await run(restored, async rpc => {
    await retry(rpc);
    await retry(rpc, fresh, committed);
  });
  const final = orderedBytes(restored);
  assert.deepEqual(final, written);
  offline(restored, "downgrade");
  offline(restored, "verify");
  assert.deepEqual(readFileSync(journal(restored)), final);
  const receipts = final.toString().trimEnd().split("\n").flatMap(line => JSON.parse(line).receipts);
  const replay = await store.load();
  for (const { mutationId } of [lease, fresh]) {
    const occurrences = receipts.filter(r => r.mutationId === mutationId);
    assert.equal(occurrences.length, 1);
    assert.deepEqual(replay.receipts.filter(r => r.mutationId === mutationId), occurrences);
  }
  for (const name of [history, bindings]) assert.equal(digest(readFileSync(join(backup, name))), pinned[name]);
  t.diagnostic(`Restored ${rows.length} transactions, ${projection.receipts.length} receipts, ${exact.length} bytes`);
  t.diagnostic(`Verified ${replay.receipts.length} receipts, ${final.length} bytes after append and restart`);
});
