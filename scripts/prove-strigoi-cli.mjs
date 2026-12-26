// Opt-in local integration. Real native processes, Unix sockets and CLI maintenance
// host. A test Cargo shim stages a copy of the prebuilt binary instead of compiling.
import { strict as assert } from "node:assert";
import { once } from "node:events";
import { spawn, execFileSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { chmodSync, copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync,
  realpathSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { register } from "tsx/esm/api";
import { brokerRpc } from "../contrib/workspace-operator/operator.mjs";

const unregister = register();
const { LocalMaintenance } = await import("../src/cli/strigoi-maintenance-local.ts");
await unregister();
const artifact = resolve(process.env.CARGO_TARGET_DIR ?? fileURLToPath(new URL("../native/target", import.meta.url)),
  "debug/cyberdeck-broker");
const python = execFileSync("python3", ["-I", "-c", "import sys; print(sys.executable)"], { encoding: "utf8" }).trim();
const newline = "\n";
const put = (path, text, mode = 0o600) => writeFileSync(path, text, { flag: "wx", mode });
async function until(description, check) {
  const end = Date.now() + 90_000;
  do {
    if (await check()) return;
    await sleep(100);
  } while (Date.now() < end);
  throw new Error(description + " timed out");
}

test("CLI hands off a resident, unwinds a broken build and replaces exactly one private broker", async t => {
  const previous = process.env.CYBERDECK_TEST_PREVIOUS_BROKER;
  const originalImage = previous ? resolve(previous) : artifact;
  assert.ok(lstatSync(artifact).isFile() && lstatSync(originalImage).isFile());
  const digest = path => createHash("sha256").update(readFileSync(path)).digest("hex");
  const baseline = digest(originalImage), candidate = digest(artifact);
  if (previous) assert.notEqual(baseline, candidate, "Cross-build proof requires distinct binaries");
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
  const before = { ...process.env };
  // This script runs alone in a dedicated Node test subprocess.
  function setEnv(env) {
    for (const key of Object.keys(process.env)) delete process.env[key];
    Object.assign(process.env, env);
  }
  for (const dir of [state, work, bin, code, cargo, native, dist]) mkdirSync(dir, { recursive: true, mode: 0o700 });
  copyFileSync(originalImage, launcher);
  copyFileSync(artifact, join(root, "candidate"));
  chmodSync(join(root, "candidate"), 0o700);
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
  await until("private socket", () => existsSync(socket));
  assert.equal((await status()).pid, original.pid);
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
  put(join(root, "quote"), "Please rebuild and restart this fixture broker.");
  put(join(root, "invoke"), request);
  const receipt = join(root, "receipt");
  await until("request from resident child", () => existsSync(receipt) && lstatSync(receipt).size > 0);
  const result = readFileSync(receipt, "utf8").trim();
  assert.ok(result.startsWith("{"), result.slice(-600));
  const complete = JSON.parse(result);
  assert.equal(complete.outcome, "completed", JSON.stringify(complete));
  assert.notEqual(complete.brokerPid, original.pid);
  assert.equal((await status()).pid, complete.brokerPid);
  assert.equal(digest(launcher), candidate);
  if (previous) t.diagnostic(`Verified broker upgrade ${baseline} -> ${candidate}`);
  assert.deepEqual(await new LocalMaintenance(install, request).run("rebuild-and-restart"), complete);
  assert.deepEqual(builds(), [fail, request]);
  const after = await inspect();
  assert.equal(after.ownership, "owned");
  assert.deepEqual([after.runtime.id, after.runtime.pid, after.runtime.generation, after.state.incarnation],
    [id, first.runtime.pid, first.runtime.generation, first.state.incarnation]);
  assert.equal(readFileSync(join(root, "launches"), "utf8"), launch);
  const nonce = randomUUID();
  await rpc("session.send", { sessionId: id, data: Buffer.from("probe " + nonce + newline).toString("base64") }, 5000);
  await until("reattached PTY", async () => {
    const reply = await rpc("session.snapshot", { sessionId: id }, 5000);
    return Buffer.from(reply.data, "base64").toString().includes(" " + nonce);
  });
  await rpc("session.stop", { sessionId: id }, 10_000);
  await until("fixture suspension", async () => (await inspect()).state.desired === "suspended");
});
