import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import { randomUUID } from "node:crypto";
import {
  chmodSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, renameSync, rmSync, symlinkSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { setTimeout as pause } from "node:timers/promises";
import { afterEach, expect, it, vi } from "vitest";
import { LocalMaintenance, maintainStrigoi } from "../../src/cli/strigoi-maintenance-local.js";
import { MaintenanceJournal } from "../../src/cli/strigoi-maintenance.js";

// The sandbox prohibits socket listeners. Use a one-message file transport for these
// synthetic children. Keep real PIDs, ownership, journal, build, install and rollback.
const node = "#!" + process.execPath + "\n";
const build = node + `
const fs = require("node:fs");
const args = process.argv.slice(2);
fs.appendFileSync("events", "build\\n");
fs.writeFileSync("arguments", JSON.stringify({ args, keys: Object.keys(process.env) }));
if (fs.existsSync("fail-build")) process.exit(1);
const target = args[args.indexOf("--target-dir") + 1] + "/release";
fs.mkdirSync(target);
fs.copyFileSync("new-broker", target + "/cyberdeck-broker");
`;

function brokerScript(label: string) {
  return node + `
const fs = require("node:fs");
const label = "${label}";
if (process.argv[2] === "--version") { console.log("0.1.0"); process.exit(); }
if (label === "new" && fs.existsSync("fail-start")) process.exit(2);
const socket = process.argv[3], state = process.argv[5];
const fixture = JSON.parse(fs.readFileSync("fixture.json"));
const { requestId, sessionId, supervisorPid, operatorPid } = fixture;
const row = { id: sessionId, generation: 1, pid: 321, executionState: "active", exitCode: null };
let phase = fs.existsSync("detached") ? "detached" : "attached";
fs.appendFileSync("events", label + "-start-" + process.pid + "\\n");
function reply(method, params) {
  fs.appendFileSync("events", label + "-" + (params.action || method) + "\\n");
  if (method === "broker.status") return { healthy: true, pid: process.pid, workers: { activeWorkers: 0 } };
  if (method === "session.list") return [row];
  if (method === "strigoi.inspect") return {
    ownership: "owned", readiness: "passive", runtime: row,
    state: { desired: "enabled", activeBinding: { sessionId }, incarnation: 2, activeGeneration: 1 },
  };
  if (method === "broker.shutdown" && phase === "detached") return { shuttingDown: true };
  if (method !== "strigoi.maintenance" || params.requestId !== requestId) throw Error("wrong method or ID");
  const marker = state + "/maintenance-" + requestId + ".operator";
  const stat = fs.lstatSync(marker);
  if (!stat.isFile() || stat.nlink !== 1 || (stat.mode & 0o777) !== 0o600 ||
    fs.readFileSync(marker, "utf8") !== String(operatorPid)) throw Error("wrong operator proof");
  if (params.action === "prepare") { fs.writeFileSync("detached", "1"); phase = "detached"; }
  if (params.action === "adopt") phase = "attached";
  if (params.action === "abort") phase = "aborted";
  return { phase, ready: true, sessionId, generation: 1, incarnation: 2, requestId, brokerPid: process.pid, supervisorPid };
}
fs.writeFileSync(socket, String(process.pid), { mode: 0o600 });
fs.writeFileSync("ready", "1");
function stop() { fs.unlinkSync(socket); clearInterval(timer); }
const timer = setInterval(() => {
  if (fs.existsSync("finish")) return stop();
  if (!fs.existsSync("request")) return;
  const { method, params } = JSON.parse(fs.readFileSync("request"));
  fs.unlinkSync("request");
  const result = reply(method, params);
  fs.writeFileSync("answer.tmp", JSON.stringify(result));
  fs.renameSync("answer.tmp", "answer");
  if (result.shuttingDown) stop();
}, 5);
setTimeout(() => process.exit(5), 40000).unref();
`;
}

const cleanup: Array<() => Promise<void>> = [];
afterEach(async () => {
  vi.restoreAllMocks();
  vi.unstubAllEnvs();
  while (cleanup.length) await cleanup.pop()!();
});

function fixture() {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "cdm-")));
  const state = join(root, "state"), home = join(root, "home"), socket = join(root, "s");
  const cargo = join(home, ".cargo/bin/cargo");
  const binary = join(root, "dist/native/bin", `${process.platform}-${process.arch}`, "cyberdeck-broker");
  const requestId = randomUUID();
  const marker = join(state, `maintenance-${requestId}.operator`);
  for (const dir of [state, dirname(cargo), dirname(binary), join(root, "native")]) {
    mkdirSync(dir, { recursive: true, mode: 0o700 });
  }
  writeFileSync(cargo, build, { mode: 0o700 });
  writeFileSync(binary, brokerScript("old"), { mode: 0o700 });
  writeFileSync(join(root, "new-broker"), brokerScript("new"), { mode: 0o700 });
  writeFileSync(join(root, "native/Cargo.toml"), "");
  writeFileSync(join(root, "native/Cargo.lock"), "");
  const installation = { root, state, home, socket };
  const host = new LocalMaintenance(installation, requestId);
  const children: ChildProcess[] = [];
  cleanup.push(async () => {
    writeFileSync(join(root, "finish"), "");
    for (let attempt = 0; attempt < 50 && existsSync(socket); attempt++) await pause(20);
    for (const child of children) if (child.exitCode === null && !child.signalCode) child.kill();
    rmSync(root, { force: true, recursive: true });
  });

  async function start() {
    const env = { HOME: home, XDG_STATE_HOME: state, CYBERDECK_BROKER_SOCKET: socket };
    const supervisor = spawn(process.execPath, ["-e", "setTimeout(() => {}, 40000)"], { cwd: root, env });
    children.push(supervisor);
    writeFileSync(join(root, "fixture.json"), JSON.stringify({
      requestId, sessionId: randomUUID(), supervisorPid: supervisor.pid, operatorPid: process.pid,
    }));
    const old = spawn(binary, ["--socket-path", socket, "--state-dir", state], { cwd: root, env });
    children.push(old);
    let error = "";
    old.stderr?.on("data", bytes => { error += String(bytes); });
    for (let attempt = 0; attempt < 250 && !existsSync(join(root, "ready")); attempt++) {
      if (old.exitCode !== null) throw new Error(error);
      await pause(20);
    }
    expect(existsSync(join(root, "ready"))).toBe(true);
    vi.spyOn(host, "connect").mockImplementation(async () => {
      const owner = readFileSync(socket, "utf8");
      return {
        async request(method, params) {
          expect(readFileSync(socket, "utf8")).toBe(owner);
          writeFileSync(join(root, "request.tmp"), JSON.stringify({ method, params }));
          renameSync(join(root, "request.tmp"), join(root, "request"));
          const answer = join(root, "answer");
          for (let attempt = 0; attempt < 500 && !existsSync(answer); attempt++) await pause(10);
          const data = JSON.parse(readFileSync(answer, "utf8"));
          rmSync(answer);
          return data;
        },
        close() {},
      };
    });
    // The script's mapped image is the interpreter. PIDs and their liveness are real.
    vi.spyOn(host, "processStamp").mockImplementation((pid, image) => {
      process.kill(pid, 0);
      if (image) expect(image).toEqual(host.current());
      else expect(pid).toBe(supervisor.pid);
      return "fixture-" + pid;
    });
    return { old, supervisor };
  }
  return { root, state, marker, socket, host, requestId, binary, start, installation };
}

it.each(["success", "fail-build", "fail-start"])("stages with real synthetic children and file transport (%s)", { timeout: 30_000 }, async mode => {
  const f = fixture();
  if (mode !== "success") writeFileSync(join(f.root, mode), "");
  const { old, supervisor } = await f.start();
  const report = await f.host.run("rebuild-and-restart");
  const outcome = mode === "success" ? "completed" : mode === "fail-build" ? "aborted" : "rolled-back";
  const events = readFileSync(join(f.root, "events"), "utf8").trim().split("\n");
  expect(report, JSON.stringify(events)).toMatchObject({ outcome, previousBrokerPid: old.pid, supervisorPid: supervisor.pid });
  expect(events.indexOf("old-prepare")).toBeLessThan(events.indexOf("build"));
  expect(events.filter(line => line === "build")).toHaveLength(1);
  expect(readFileSync(f.binary, "utf8")).toBe(brokerScript(mode === "success" ? "new" : "old"));
  expect(existsSync(f.marker)).toBe(false);
  expect(existsSync(f.host.directory)).toBe(false);
  if (mode === "fail-build") {
    expect(events).not.toContain("old-broker.shutdown");
    expect(report.brokerPid).toBe(old.pid);
    expect(old.exitCode).toBeNull();
  } else {
    expect(events.indexOf("build")).toBeLessThan(events.indexOf("old-broker.shutdown"));
    expect(report.brokerPid).not.toBe(old.pid);
    expect(old.exitCode).toBe(0);
  }
  expect(events).toContain(mode === "success" ? "new-adopt" : "old-abort");
  expect(supervisor.exitCode).toBeNull();
  const receipt = join(f.state, "strigoi-maintenance", f.requestId + ".json");
  expect(lstatSync(receipt).mode & 0o777).toBe(0o600);
  const record = MaintenanceJournal.parse(JSON.parse(readFileSync(receipt, "utf8")));
  expect(record).toMatchObject({ step: outcome, rollback: mode === "fail-start" });
  if (mode === "fail-start") {
    expect(record.childPid).toBe(report.brokerPid);
    expect(record.staged?.digest).toEqual(expect.any(String));
    expect(record.staged?.digest).not.toBe(record.original.digest);
    expect(f.host.current()).toEqual(record.backup);
  }
  const { args, keys } = JSON.parse(readFileSync(join(f.root, "arguments"), "utf8"));
  expect(args).toEqual(["build", "--offline", "--release", "--locked", "--manifest-path", join(f.root, "native/Cargo.toml"),
    "--target-dir", expect.stringContaining(f.host.directory + "/build-"), "-p", "cyberdeck-broker", "--bin", "cyberdeck-broker"]);
  expect(keys).not.toContain("NODE_OPTIONS");
  expect((await new LocalMaintenance(f.installation, f.requestId).run("rebuild-and-restart")).outcome).toBe(outcome);
  expect(readFileSync(join(f.root, "events"), "utf8").trim().split("\n")).toEqual(events);
});

it("holds an unresolved startup at the replay deadline and adopts that same child on retry", { timeout: 30_000 }, async () => {
  const f = fixture();
  await f.start();
  const save = f.host.save.bind(f.host);
  vi.spyOn(f.host, "save").mockImplementation(record => {
    save(record);
    if (record.step === "launched") {
      // The spawn callback records the PID immediately before launch starts
      // polling for a listener. Advance only the deadline and first poll.
      const start = Date.now();
      vi.spyOn(Date, "now").mockReturnValueOnce(start).mockReturnValueOnce(start + 180_001);
    }
  });
  expect(await f.host.run("rebuild-and-restart")).toMatchObject({
    outcome: "held", reason: expect.stringContaining("Startup outcome unknown"),
  });
  const pending = f.host.load();
  expect(pending).toMatchObject({ step: "launched", rollback: false, childPid: expect.any(Number) });
  expect(f.host.current()).toEqual(pending?.staged);
  await vi.waitFor(() => expect(existsSync(f.socket)).toBe(true), { timeout: 5000 });
  expect(await f.host.run("rebuild-and-restart")).toMatchObject({ outcome: "completed", brokerPid: pending?.childPid });
  const events = readFileSync(join(f.root, "events"), "utf8").trim().split("\n");
  expect(events.filter(line => line.startsWith("new-start-"))).toEqual([`new-start-${pending?.childPid}`]);
  expect(events.filter(line => line === "new-adopt")).toHaveLength(1);
  expect(events).not.toContain("old-abort");
});

it("refuses symlinked or writable launcher artifacts", () => {
  const f = fixture();
  chmodSync(f.binary, 0o777);
  expect(() => f.host.current()).toThrow("Unsafe");
  rmSync(f.binary);
  symlinkSync(join(f.root, "new-broker"), f.binary);
  expect(() => new LocalMaintenance(f.installation, f.requestId)).toThrow("outside trusted checkout");
});

it.each(["orphan", "pending", "wrong-inode", "legacy"])(
  "holds before prepare on an unsafe or unsupported SQLite selection (%s)", { timeout: 30_000 }, async kind => {
    const f = fixture();
    const parent = join(f.state, "orchestration");
    const id = randomUUID();
    const generation = "coordination-sqlite-" + id;
    const journal = join(parent, "worker-coordination-v1.jsonl");
    const db = join(parent, generation, "store.sqlite");
    mkdirSync(dirname(db), { recursive: true, mode: 0o700 });
    writeFileSync(db, "", { mode: 0o600 });
    if (kind !== "orphan") {
      const file = lstatSync(db, { bigint: true });
      const ino = kind === "wrong-inode" ? 0n : file.ino;
      writeFileSync(join(parent, "coordination-sqlite.guard"),
        `{"id":"${id}","dev":${file.dev},"ino":${ino}}`, { mode: 0o600 });
      if (kind === "pending") writeFileSync(journal, "", { mode: 0o600 });
      else symlinkSync(generation + "/.", journal);
    }
    const { old } = await f.start();
    const report = await f.host.run("rebuild-and-restart");
    expect(report.outcome).toBe("held");
    expect(report.reason).toContain(kind === "legacy" ? "SQLite coordination support" : "offline verification");
    expect(readFileSync(join(f.root, "events"), "utf8")).not.toMatch(/prepare|build|shutdown/);
    expect(old.exitCode).toBeNull();
    expect(f.host.load()).toBeUndefined();
  },
);

it("revalidates the backup before a resumed build can execute", async () => {
  const f = fixture();
  mkdirSync(dirname(f.host.directory), { mode: 0o700 });
  const original = f.host.current();
  const backup = f.host.preflight(original);
  writeFileSync(join(f.host.directory, "rollback"), "changed");
  await expect(f.host.build({ original, backup })).rejects.toThrow("known-good broker changed");
  expect(existsSync(join(f.root, "arguments"))).toBe(false);
  expect(f.host.current()).toEqual(original);
});

it("does not clobber a foreign operator proof or follow a link", async () => {
  const f = fixture();
  writeFileSync(f.marker, String(process.pid), { mode: 0o600 });
  await expect(f.host.run("status")).rejects.toThrow("still owned");
  expect(readFileSync(f.marker, "utf8")).toBe(String(process.pid));
  rmSync(f.marker);
  symlinkSync(f.binary, f.marker);
  await expect(f.host.run("status")).rejects.toThrow("Unsafe");
  expect(lstatSync(f.marker).isSymbolicLink()).toBe(true);
});

it("reclaims only a stale proof with a confirmed dead owner", async () => {
  const f = fixture();
  const owner = spawnSync(process.execPath, ["-e", "process.exit(0)"], {
    cwd: f.root, env: { HOME: f.installation.home, XDG_STATE_HOME: f.state, CYBERDECK_BROKER_SOCKET: f.socket },
  });
  expect(owner.status).toBe(0);
  writeFileSync(f.marker, String(owner.pid), { mode: 0o600 });
  expect((await f.host.run("status")).outcome).toBe("held");
  expect(existsSync(f.marker)).toBe(false);
});

it("rejects a regular file in place of a private socket", async () => {
  const f = fixture();
  writeFileSync(f.socket, "not a socket", { mode: 0o600 });
  expect(await f.host.run("rebuild-and-restart")).toMatchObject({ outcome: "held", reason: "Expected a private operator broker socket" });
  expect(readFileSync(f.socket, "utf8")).toBe("not a socket");
  expect(existsSync(f.marker)).toBe(false);
});

it("refuses an unsafe broker log before any detach", async () => {
  const f = fixture();
  symlinkSync(f.binary, join(f.state, "broker.log"));
  expect(() => f.host.preflight(f.host.current())).toThrow("Unsafe");
});

it("refuses a managed worker invocation even with explicit command flags", async () => {
  vi.stubEnv("CYBERDECK_PROCESS_ROLE", "worker");
  expect(await maintainStrigoi({ requestId: randomUUID(), action: "rebuild-and-restart" }))
    .toMatchObject({ outcome: "held", reason: "Use the operator shell or the verified resident request route" });
});

it("rejects overlapping operations under the crash-released installation lock", async () => {
  const f = fixture();
  let resolve!: () => void;
  const waiting = new Promise<void>(done => { resolve = done; });
  vi.spyOn(f.host, "connect").mockImplementation(async () => { await waiting; throw new Error("offline"); });
  const first = f.host.run("rebuild-and-restart");
  try {
    await vi.waitFor(() => expect(existsSync(f.marker)).toBe(true));
    await expect(new LocalMaintenance(f.installation, randomUUID()).run("status")).rejects.toThrow("invocation is running");
  } finally { resolve(); await first; }
  expect(existsSync(f.marker)).toBe(false);
});
