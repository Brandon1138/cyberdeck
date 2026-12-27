// Opt-in local integration. Real native processes, Unix sockets and CLI maintenance
// host. A test Cargo shim stages a copy of the prebuilt binary instead of compiling.
import { strict as assert } from "node:assert";
import { once } from "node:events";
import { spawn, execFileSync, spawnSync } from "node:child_process";
import { createHash, generateKeyPairSync, randomUUID } from "node:crypto";
import { chmodSync, copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync,
  realpathSync, renameSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { register } from "tsx/esm/api";
import { brokerRpc } from "../contrib/workspace-operator/operator.mjs";
import { createRelay } from "../contrib/workspace-operator/pilot-core.mjs";
import { createDirect } from "../contrib/workspace-operator/pilot-direct.mjs";
import { signDecision } from "../contrib/workspace-operator/pilot-dot.mjs";
import { openLedger } from "../contrib/workspace-operator/pilot-ledger.mjs";
import { createMaintenance } from "../contrib/workspace-operator/pilot-maintain.mjs";

const unregister = register();
const { LocalMaintenance } = await import("../src/cli/strigoi-maintenance-local.ts");
const { WorkerCoordinationStore } = await import("../src/persistence/worker-coordination-store.ts");
const { openPrivateAppendFile } = await import("../src/persistence/private-files.ts");
const { tryAcquireFileLock } = await import("../src/persistence/journal-exclusivity.ts");
await unregister();
const artifact = resolve(process.env.CARGO_TARGET_DIR ?? fileURLToPath(new URL("../native/target", import.meta.url)),
  "debug/cyberdeck-broker");
const python = execFileSync("python3", ["-I", "-c", "import sys; print(sys.executable)"], { encoding: "utf8" }).trim();
const newline = "\n";
const scenario = process.env.CYBERDECK_TEST_COORDINATION_STORE;
const rollback = scenario === "rollback";
const incompatible = scenario === "incompatible";
const mode = rollback || incompatible ? "activate" : scenario;
if (mode !== undefined) assert.ok(["activate", "shadow"].includes(mode), "Unknown coordination test scenario");
const legacy = process.env.CYBERDECK_TEST_V1_BROKER;
const offline = (state, action, env, binary = artifact) => execFileSync(binary, ["--state-dir", state, "--coordination-store", action],
  { env, cwd: state, stdio: "pipe", timeout: 30_000 });
const put = (path, text, mode = 0o600) => writeFileSync(path, text, { flag: "wx", mode });
async function until(description, check) {
  const end = Date.now() + 90_000;
  do {
    if (await check()) return;
    await sleep(100);
  } while (Date.now() < end);
  throw new Error(description + " timed out");
}

if (scenario === "activate") test("native import and downgrade preserve historical TypeScript replay and bytes", async t => {
  const root = realpathSync(mkdtempSync("/tmp/cd-interop-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const env = { HOME: root, TMPDIR: root, PATH: root, XDG_STATE_HOME: root, LANG: "C" };
  for (const name of ["checkpoint", "journal"]) {
    const state = join(root, name);
    mkdirSync(join(state, "orchestration"), { mode: 0o700, recursive: true });
    const store = new WorkerCoordinationStore(state);
    const bytes = readFileSync(new URL(`../native/broker/tests/oracles/p2-coord/${name}.jsonl`, import.meta.url));
    assert.equal(bytes.at(-1), 10);
    const source = Buffer.concat([bytes, Buffer.from('{"torn":')]);
    put(store.path, source);
    const archive = store.path + "." + randomUUID() + ".archive";
    put(archive, "not replayable\n");
    const expected = await store.load();
    offline(state, "activate", env);
    offline(state, "verify", env);
    assert.ok(lstatSync(store.path).isSymbolicLink());
    assert.deepEqual(readFileSync(join(store.path, "source.jsonl")), source);
    // Even the pre-guard direct appender's open must fail on the selector.
    await assert.rejects(openPrivateAppendFile(store.path), { code: "EISDIR" });
    const generation = realpathSync(store.path);
    assert.ok(generation.startsWith(join(state, "orchestration/coordination-sqlite-")));
    const moved = join(state, "missing-generation");
    renameSync(generation, moved);
    try {
      await assert.rejects(openPrivateAppendFile(store.path), { code: "ENOENT" });
      assert.ok(!existsSync(generation));
      await assert.rejects(store.append({}), { code: "SCHEMA_VERSION_UNSUPPORTED" });
    } finally { renameSync(moved, generation); }
    await assert.rejects(store.load(), { code: "SCHEMA_VERSION_UNSUPPORTED" });
    await assert.rejects(store.append({}), { code: "SCHEMA_VERSION_UNSUPPORTED" });
    offline(state, "downgrade", env);
    assert.deepEqual(readFileSync(store.path), bytes);
    assert.deepEqual(await store.load(), expected);
    assert.equal(readFileSync(archive, "utf8"), "not replayable\n");
    await store.append({});
    offline(state, "verify", env);
    assert.deepEqual(await store.load(), expected);
  }
});

test("CLI hands off a resident, unwinds a broken build and replaces exactly one private broker", async t => {
  // Exercise an exact paired upgrade with no other sessions. The default
  // scenario also tests resident initiation and approval to stop a bystander.
  const solo = process.env.CYBERDECK_TEST_SIGNED_SOLO === "1";
  const previous = process.env.CYBERDECK_TEST_PREVIOUS_BROKER;
  const originalImage = previous ? resolve(previous) : artifact;
  const previousLayout = process.env.CYBERDECK_TEST_PREVIOUS_4K === "1";
  if (previousLayout) assert.ok(scenario === "activate" && solo && previous,
    "4 KiB import requires a signed solo upgrade from an explicit predecessor");
  if (rollback || incompatible) assert.ok(solo && !previous, "Failure probes require signed solo and no previous override");
  if (incompatible) assert.ok(legacy && lstatSync(legacy).isFile(), "A trusted v1 test image is required");
  assert.ok(lstatSync(artifact).isFile() && lstatSync(originalImage).isFile());
  const digest = path => createHash("sha256").update(readFileSync(path)).digest("hex");
  const baseline = digest(originalImage);
  assert.doesNotMatch(python, /\s/);
  const root = realpathSync(mkdtempSync("/tmp/cd-proof-"));
  const home = join(root, "home"), state = join(root, "state"), socket = join(root, "broker.sock");
  const work = join(root, "work"), bin = join(root, "bin"), code = join(home, ".codex");
  const cargo = join(home, ".cargo/bin"), native = join(root, "native"), alive = join(root, "alive");
  const dist = join(root, "dist/native/bin", process.platform + "-" + process.arch);
  const launcher = join(dist, "cyberdeck-broker");
  const install = { root, state, socket, home };
  const cleanEnv = { HOME: home, CODEX_HOME: code, PATH: bin, TMPDIR: root, XDG_STATE_HOME: state,
    CYBERDECK_BROKER_SOCKET: socket, LANG: "C" };
  const store = new WorkerCoordinationStore(state);
  const instructions = join(state, "orchestration/instructions.jsonl");
  const observedAt = "2026-12-15T00:00:00.000Z";
  const obligations = ["queued", "acknowledged"].map(status => ({
    id: randomUUID(), messageId: randomUUID(), actorSessionId: randomUUID(), targetSessionId: randomUUID(),
    message: "Synthetic instruction", hop: 0, status, createdAt: observedAt, updatedAt: observedAt,
    ...(status === "queued" ? { deliveryAttemptAt: observedAt } : { submittedAt: observedAt, expectedTurn: 1 }),
  }));
  const before = { ...process.env };
  // This script runs alone in a dedicated Node test subprocess.
  function setEnv(env) {
    for (const key of Object.keys(process.env)) delete process.env[key];
    Object.assign(process.env, env);
  }
  for (const dir of [state, work, bin, code, cargo, native, dist]) mkdirSync(dir, { recursive: true, mode: 0o700 });
  copyFileSync(originalImage, launcher);
  const staged = join(root, "candidate");
  if (rollback) {
    // Forward both probes to a real compatible build. Fail the actual launch
    // definitively before opening state or binding a listener.
    copyFileSync(artifact, join(root, "compatible"));
    chmodSync(join(root, "compatible"), 0o700);
    put(staged, `#!/bin/sh
case "$1" in
  --version|--coordination-store-version) exec '${root}/compatible' "$@" ;;
  *) echo "Synthetic broker failed before listen" >&2
     exit 33 ;;
esac
`, 0o700);
  } else copyFileSync(incompatible ? legacy : artifact, staged);
  chmodSync(join(root, "candidate"), 0o700);
  const candidate = digest(staged);
  if (previous || rollback || incompatible) assert.notEqual(baseline, candidate, "Cross-build proof requires distinct binaries");
  chmodSync(launcher, 0o700);
  put(alive, "");
  put(join(code, "auth.json"), "{}");
  for (const file of ["Cargo.toml", "Cargo.lock"]) put(join(native, file), "# fixture\n");
  const worker = fileURLToPath(new URL("./strigoi-request-fixture.mjs", import.meta.url));
  const provider = readFileSync(new URL("./strigoi-maintenance-provider.py", import.meta.url), "utf8")
    .replace("            challenge = root", [
      '            if (root / "invoke").is_file():',
      '                import subprocess',
      '                (root / "invoke").rename(root / "invoked")',
      '                request = (root / "invoked").read_text()',
      '                with (root / "receipt").open("xb") as out:',
      '                    subprocess.Popen([' + JSON.stringify(process.execPath) + ', ' + JSON.stringify(worker) + ', request, session],',
      '                        cwd=root, env=dict(os.environ, CYBERDECK_PROCESS_ROLE="resident", CYBERDECK_BROKER_SOCKET=str(root / "broker.sock")),',
      '                        stdin=(root / "quote").open("rb"), stdout=out, stderr=out)',
      '            challenge = root',
    ].join(newline))
    // A second, ordinary session that a restart is expected to end.
    .replace('    else:\n        raise SystemExit("unexpected', [
      '    elif exe.name == "codex" and args == ["app-server"]:',
      '        for line in sys.stdin:',
      '            frame = json.loads(line)',
      '            if "id" in frame: print(json.dumps({"id": frame["id"], "result": {"config": {}}}), flush=True)',
      '    elif exe.name == "codex" and os.isatty(0):',
      '        (root / "worker").write_text(str(os.getpid()))',
      '        print("› worker ready\\r", flush=True)',
      '        while (root / "alive").is_file(): time.sleep(0.05)',
      '    else:',
      '        raise SystemExit("unexpected',
    ].join(newline));
  for (const name of ["codex", "node"]) put(join(bin, name), "#!" + python + " -I\n" + provider, 0o700);
  put(join(cargo, "cargo"), "#!" + python + " -I\n" + [
    "import json, shutil, sys, os",
    "from pathlib import Path",
    "root = Path.cwd()",
    "assert root.name.startswith('cd-proof-') and root / 'home' == Path.home()",
    "assert '--locked' in sys.argv and '--offline' in sys.argv and '--release' in sys.argv",
    "request = json.loads((root / 'state/strigoi-maintenance/current.json').read_text())",
    "assert request['step'] == 'detached'",
    "with (root/'builds').open('a') as log: print(request['requestId'], file=log)",
    "if (root/'build-failure').exists(): sys.exit(12)",
    "dest = Path(sys.argv[sys.argv.index('--target-dir')+1]) / 'release'",
    "assert dest.resolve().is_relative_to(root / 'dist')",
    "dest.mkdir()",
    "shutil.copy2(root/'candidate', dest/'cyberdeck-broker')",
  ].join(newline), 0o700);
  if (mode) {
    try {
      // A missing controller forces a real startup mutation even with no workers.
      await store.append({ liveness: [{
        controller: { controllerId: "fixture", familyId: "fixture", scope: { kind: "fleet", scopeId: "fleet" } },
        state: "connected", observedAt, reason: "fixture",
        session: { sessionId: randomUUID(), generation: 1 },
      }] });
      put(instructions, obligations.map(row => JSON.stringify(row) + newline).join(""));
      // Create a genuine old layout when requested. Read the header only
      // while both brokers are stopped, never on an active SQLite inode.
      offline(state, mode, cleanEnv, previousLayout ? originalImage : artifact);
      if (previousLayout) {
        assert.notEqual(baseline, candidate);
        assert.equal(readFileSync(join(store.path, "store.sqlite")).readUInt16BE(16), 4096);
        t.diagnostic("Predecessor created a 4 KiB selected generation");
      }
      offline(state, "verify", cleanEnv);
      assert.equal(lstatSync(store.path).isSymbolicLink(), mode === "activate");
      if (scenario === "activate" && legacy) {
        assert.ok(lstatSync(legacy).isFile());
        assert.notEqual(digest(legacy), candidate);
        const refused = spawnSync(resolve(legacy), ["--socket-path", socket, "--state-dir", state],
          { cwd: work, env: cleanEnv, encoding: "utf8", timeout: 15_000 });
        assert.ifError(refused.error);
        assert.equal(refused.status, 1);
        assert.match(refused.stderr, /Is a directory .*os error 21/);
        assert.ok(!existsSync(socket));
        assert.ok(!existsSync(join(state, "events.jsonl")));
        offline(state, "verify", cleanEnv);
        t.diagnostic(`Fenced legacy broker ${digest(legacy)} on SQLite state`);
      }
    } catch (error) {
      rmSync(root, { force: true, recursive: true });
      throw error;
    }
  }
  setEnv(cleanEnv);
  const original = spawn(launcher, ["--socket-path", socket, "--state-dir", state],
    { cwd: work, env: cleanEnv, stdio: "ignore" });
  const closed = once(original, "exit");
  const rpc = brokerRpc(socket);
  const status = () => rpc("broker.status", {}, 5_000);
  const inspect = () => rpc("strigoi.inspect", {}, 10_000);
  const builds = () => readFileSync(join(root, "builds"), "utf8").trim().split(newline);
  t.after(async () => {
    try {
      if (existsSync(alive)) unlinkSync(alive);
      // The socket lives in this fresh mode-0700 directory. Never signal RPC PIDs.
      if (existsSync(socket) && lstatSync(socket).isSocket()) {
        const owner = await status().catch(() => undefined);
        if (owner?.healthy) await rpc("broker.shutdown", {}, 5000).catch(() => {});
      }
      if (!original.signalCode && original.exitCode === null) {
        await Promise.race([closed, sleep(1500)]);
        if (!original.signalCode && original.exitCode === null) original.kill("SIGTERM");
      }
      await closed;
      await until("private broker exit", () => !existsSync(socket));
      rmSync(root, { force: true, recursive: true });
    } finally { setEnv(before); }
  });
  await until("private socket", () => existsSync(socket) || original.exitCode !== null);
  assert.equal(original.exitCode, null, "Original build exited before listen");
  assert.equal((await status()).pid, original.pid);
  if (mode) assert.throws(() => offline(state, "verify", cleanEnv), /Stop the broker/);
  await rpc("strigoi.configure", { cwd: work, provider: "codex", model: "fixture-local", mutationId: randomUUID() }, 20_000);
  // Ownership is visible before the binding commits. Compare against the committed incarnation.
  await until("resident ownership", async () => {
    const { ownership, state } = await inspect();
    return ownership === "owned" && state.incarnation > 0 && existsSync(join(root, "launches"));
  });
  const first = await inspect();
  const id = first.runtime.id;
  const launch = readFileSync(join(root, "launches"), "utf8");
  const fail = randomUUID();
  put(join(root, "build-failure"), "");
  const retained = await new LocalMaintenance(install, fail).run("rebuild-and-restart");
  assert.equal(retained.outcome, "aborted", JSON.stringify(retained));
  assert.deepEqual(builds(), [fail]);
  assert.equal((await status()).pid, original.pid);
  assert.equal(digest(launcher), baseline);
  assert.equal((await inspect()).runtime.pid, first.runtime.pid);
  unlinkSync(join(root, "build-failure"));
  const request = randomUUID();
  const unrelated = new LocalMaintenance(install, randomUUID(), { sessionId: id, digest: "a".repeat(64) });
  const denied = await unrelated.run("rebuild-and-restart");
  assert.equal(denied.outcome, "held");
  assert.deepEqual(builds(), [fail]);
  let complete;
  if (solo) {
    await restartFromPhone();
  } else {
    put(join(root, "quote"), "Please rebuild and restart this fixture broker.");
    put(join(root, "invoke"), request);
    const receipt = join(root, "receipt");
    await until("request from resident child", () => existsSync(receipt) && lstatSync(receipt).size > 0);
    const result = readFileSync(receipt, "utf8").trim();
    assert.ok(result.startsWith("{"), result.slice(-600));
    complete = JSON.parse(result);
    assert.equal(complete.outcome, "completed", JSON.stringify(complete));
    assert.notEqual(complete.brokerPid, original.pid);
    assert.equal((await status()).pid, complete.brokerPid);
  }
  assert.equal(digest(launcher), rollback || incompatible ? baseline : candidate);
  if (previous) t.diagnostic(`Verified broker upgrade ${baseline} -> ${candidate}`);
  if (!solo) {
    assert.deepEqual(await new LocalMaintenance(install, request).run("rebuild-and-restart"), complete);
    assert.deepEqual(builds(), [fail, request]);
  }
  const after = await inspect();
  assert.equal(after.ownership, "owned");
  assert.deepEqual([after.readiness, after.adoption], [first.readiness, first.adoption]);
  assert.deepEqual([after.runtime.id, after.runtime.pid, after.runtime.generation, after.state.incarnation],
    [id, first.runtime.pid, first.runtime.generation, first.state.incarnation]);
  assert.equal(readFileSync(join(root, "launches"), "utf8"), launch);
  const nonce = randomUUID();
  await rpc("session.send", { sessionId: id, data: Buffer.from("probe " + nonce + newline).toString("base64") }, 5000);
  await until("reattached PTY", async () => {
    const reply = await rpc("session.snapshot", { sessionId: id }, 5000);
    return Buffer.from(reply.data, "base64").toString().includes(`reply ${launch.trim().split(" ")[2]} 1 ${nonce}`);
  });
  if (!solo) await restartFromPhone();
  if (mode) {
    // Independently check the live provider's parent against the first, aborted
    // handoff and the same boot counter that answered through the PTY.
    const firstRecord = new LocalMaintenance(install, fail).load();
    const challenge = randomUUID();
    put(join(root, "new-challenge"), challenge);
    renameSync(join(root, "new-challenge"), join(root, "challenge"));
    await until("provider parent", () => existsSync(join(root, "answer")));
    assert.deepEqual(JSON.parse(readFileSync(join(root, "answer"), "utf8")),
      [id, first.runtime.pid, firstRecord.supervisor.pid, launch.trim().split(" ")[2], 2, challenge]);
  }
  await rpc("session.stop", { sessionId: id }, 10_000);
  await until("fixture suspension", async () => (await inspect()).state.desired === "suspended");
  if (mode) {
    await rpc("broker.shutdown", {}, 5000);
    // close() unlinks the socket before the last native writer releases ownership.
    await until("replacement shutdown", async () => {
      if (existsSync(socket)) return false;
      const release = await tryAcquireFileLock(join(state, "broker.lock.sqlite"));
      if (!release) return false;
      release();
      return true;
    });
    offline(state, "verify", cleanEnv);
    if (previousLayout) {
      assert.equal(readFileSync(join(store.path, "store.sqlite")).readUInt16BE(16), 4096);
      t.diagnostic("Optimized broker retained the 4 KiB page size");
    }
    offline(state, mode === "activate" ? "downgrade" : "off", cleanEnv);
    offline(state, "verify", cleanEnv);
    const replay = await store.load();
    assert.equal(replay.liveness.find(x => x.controller.controllerId === "fixture")?.state, "disconnected");
    const rows = readFileSync(store.path, "utf8").trimEnd().split(newline).map(line => JSON.parse(line));
    const disconnects = rows.filter(row => row.liveness?.some(x =>
      x.controller.controllerId === "fixture" && x.state === "disconnected"));
    assert.equal(disconnects.length, 1);
    const [receipt] = disconnects[0].receipts;
    assert.equal(receipt.operation, "liveness");
    assert.deepEqual(replay.receipts.filter(x => x.mutationId === receipt.mutationId), [receipt]);
    const history = readFileSync(instructions, "utf8").trimEnd().split(newline).map(line => JSON.parse(line));
    const attempts = history.filter(row => row.id === obligations[0].id);
    assert.equal(attempts.at(-1).holdReason, "delivery-outcome-unknown");
    assert.ok(attempts.every(row => row.status === "queued" && row.deliveryAttemptAt === observedAt));
    assert.deepEqual(history.filter(row => row.id === obligations[1].id), [obligations[1]]);
    t.diagnostic(`Verified ${scenario} → JSONL with a single durable recovery receipt`);
    if (mode === "activate" && legacy) {
      const restored = spawn(resolve(legacy), ["--socket-path", socket, "--state-dir", state],
        { cwd: work, env: cleanEnv, stdio: "ignore" });
      const exited = once(restored, "exit");
      try {
        await until("legacy socket", () => existsSync(socket) || restored.exitCode !== null);
        assert.equal((await status()).pid, restored.pid);
        assert.equal((await inspect()).state.desired, "suspended");
        await rpc("broker.shutdown", {}, 5000);
        await until("legacy shutdown", () => restored.exitCode !== null);
        assert.equal(restored.exitCode, 0);
      } finally {
        if (!restored.signalCode && restored.exitCode === null) restored.kill("SIGTERM");
        await exited;
      }
      assert.deepEqual((await store.load()).receipts.filter(x => x.mutationId === receipt.mutationId), [receipt]);
      assert.equal(readFileSync(join(root, "launches"), "utf8"), launch);
      t.diagnostic("Verified legacy startup and no duplicate resident after downgrade");
    }
  }

  // The signed 501 decision and GitHub queue stay in this fixture.
  async function restartFromPhone() {
    const cyberdeckPath = join(root, "cyberdeck");
    put(cyberdeckPath, "#!/bin/sh" + newline + `exec '${process.execPath}' '${
      fileURLToPath(new URL("./strigoi-cli-fixture.mjs", import.meta.url))}' "$@"` + newline, 0o700);
    const running = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
    let other, workerPid;
    if (!solo) {
      other = await rpc("session.start", { kind: "worker", detached: true, name: "bystander", cwd: work,
        provider: "codex", model: "fixture-local", sandbox: "workspace-write", approvalMode: "prompt" }, 30_000);
      await until("second live session", () => existsSync(join(root, "worker")));
      workerPid = Number(readFileSync(join(root, "worker"), "utf8"));
      assert.ok(running(workerPid));
    }

    const { publicKey, privateKey } = generateKeyPairSync("ed25519");
    const config = { ownerId: 17, repoId: 1001, armedAt: 1, targets: {}, cyberdeckPath, direct: { maintenance: true, brokerSocket: socket,
      dot: { publicKey: publicKey.export({ type: "spki", format: "der" }).toString("base64url"), armedAt: 1 } } };
    const issues = [], published = [];
    const expectedStatus = rollback || incompatible ? "failed" : "completed";
    let blockResult = false;
    const api = { list: async () => issues, check: async () => {}, publish: async (_, packet) => {
      if (blockResult && packet.status === expectedStatus) throw new Error("Synthetic queue unavailable");
      published.push(packet);
    } };
    const ledger = openLedger(join(root, "pilot.sqlite"));
    try {
      const maintenance = createMaintenance({ api, ledger, config });
      const deck = {};
      const direct = createDirect({ api, ledger, deck, config, maintenance,
        settings: { identity: "a".repeat(32), armedAt: 1, workspaces: {}, catalog: [] } });
      const relay = createRelay({ api, ledger, config, deck, direct });
      const send = async command => {
        issues.push({ number: issues.length + 1, issueId: "node" + issues.length, authorId: 17,
          title: "501 pilot " + command.id, body: JSON.stringify(command), createdAt: new Date().toISOString() });
        await relay.tick();
        await maintenance.idle();
        await relay.flush();
        return published.filter(packet => packet.id === command.id).at(-1);
      };
      const ask = stopOtherSessions => ({ kind: "cyberdeck-pilot-v1", id: randomUUID(), action: "maintain-strigoi",
        approval: "paired", conversationId: randomUUID(), stopOtherSessions });
      if (!solo) {
        const strict = await send(ask(false));
        assert.equal(strict.status, "rejected");
        assert.match(strict.text, /worker bystander/);
        assert.ok(running(workerPid));
      }

      const command = ask(!solo);
      const proposal = await send(command);
      assert.equal(proposal.status, "approval", proposal.text);
      const approval = JSON.parse(proposal.text);
      assert.deepEqual(approval.stopping, solo ? [] : ["worker bystander"]);
      assert.equal(ledger.openMaintenance(), command.id);
      const serving = (await status()).pid;
      const servingDigest = digest(launcher);
      blockResult = !!mode;
      await send(signDecision(privateKey, { command, approval, quote: "yes", channel: "text",
        conversationId: command.conversationId }));
      if (mode) {
        // Losing publication of a terminal receipt cannot authorize a second restart.
        const terminal = ledger.get(command.id).events.at(-1);
        assert.equal(terminal.packet.status, expectedStatus, terminal.packet.text);
        assert.ok(terminal.close && !terminal.sent);
        assert.equal(ledger.openMaintenance(), null);
        blockResult = false;
        await relay.tick();
        await maintenance.idle();
        await relay.flush();
        assert.ok(ledger.get(command.id).events.at(-1).sent);
        assert.deepEqual(published.filter(p => p.id === command.id && p.status === expectedStatus), [terminal.packet]);
        const record = new LocalMaintenance(install, command.id).load();
        const step = incompatible ? "aborted" : rollback ? "rolled-back" : "completed";
        assert.deepEqual([record.requestId, record.step, record.rollback, record.childPid, record.resident.providerPid],
          [command.id, step, rollback, incompatible ? undefined : (await status()).pid, first.runtime.pid]);
        assert.equal(record.previousBrokerPid, serving);
        assert.deepEqual(record.supervisor, new LocalMaintenance(install, fail).load().supervisor);
        assert.deepEqual([record.original.digest, record.backup.digest, record.staged.digest],
          [servingDigest, servingDigest, candidate]);
        if (rollback) {
          assert.equal(terminal.packet.text, "The new build did not start. The previous broker was restored.");
          assert.match(readFileSync(join(state, "broker.log"), "utf8"), /Synthetic broker failed before listen/);
          t.diagnostic(`Restored compatible broker ${baseline} after failed launch`);
        } else if (incompatible) {
          assert.match(terminal.packet.text, /The original broker is still running.*SQLite coordination support/);
          assert.equal(original.exitCode, null);
          assert.equal((await inspect()).state.hold, undefined);
          t.diagnostic("Refused the incompatible image before shutdown and reattached the original resident");
        }
      }
      const answer = published.filter(packet => packet.id === command.id).at(-1);
      assert.equal(answer.status, expectedStatus, answer.text);
      if (incompatible) assert.equal((await status()).pid, serving);
      else assert.notEqual((await status()).pid, serving);
      assert.deepEqual(builds(), solo ? [fail, command.id] : [fail, request, command.id]);
      if (!solo) {
        await until("other session exit", () => !running(workerPid));
        const row = (await rpc("session.list", {}, 10_000)).find(session => session.id === other.id);
        assert.ok(!["active", "starting"].includes(row?.executionState), JSON.stringify(row));
      }
      const kept = await inspect();
      assert.deepEqual([kept.ownership, kept.runtime.id, kept.runtime.pid, kept.runtime.generation, kept.state.incarnation],
        ["owned", id, first.runtime.pid, first.runtime.generation, first.state.incarnation]);
      assert.equal(readFileSync(join(root, "launches"), "utf8"), launch);
      if (!incompatible) t.diagnostic(solo ? "Verified a signed 501 restart with no other sessions" : "Verified a signed 501 restart past one live worker");
    } finally { ledger.close(); }
  }
});
