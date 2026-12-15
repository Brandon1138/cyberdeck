import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { paths } from "./fixture.js";
import { launchBroker } from "./launch.js";
import { normalize } from "./report.js";

const mocks = vi.hoisted(() => ({ spawn: vi.fn(), connect: vi.fn(), execFile: vi.fn() }));
vi.mock("node:net", async importOriginal => ({ ...await importOriginal<typeof import("node:net")>(), connect: mocks.connect }));
vi.mock("node:child_process", async importOriginal => ({
  ...await importOriginal<typeof import("node:child_process")>(), spawn: mocks.spawn, execFile: mocks.execFile,
}));
vi.mock("node:timers/promises", () => ({
  setTimeout: (ms: number) => new Promise(resolve => setTimeout(resolve, ms)),
}));

const broker = { impl: "rust" as const, entry: "/tmp/fake-broker" };
const box = paths("/tmp/fake-home");
const settings = { idleSeconds: 1, latencyCalls: 2, loadClients: 3, loadSeconds: 1 };
const run = () => launchBroker(broker, box, settings, 30, new AbortController().signal);
let owner: number, killed: string[], peak: number, open: number;
class FakeSocket extends EventEmitter {
  destroyed = false;
  constructor() {
    super();
    peak = Math.max(peak, ++open);
    setTimeout(() => this.emit("connect"), 1);
  }
  write(bytes: Buffer) {
    const { id, method, params } = JSON.parse(bytes.toString());
    const result = method === "broker.status" ? { healthy: true, pid: owner }
      : method === "session.rename" ? { id: params.sessionId, name: params.name }
      : method === "thread.list" ? [] : undefined;
    const frame = result === undefined
      ? { type: "response", id, ok: false, error: { code: "METHOD_NOT_FOUND", message: method } }
      : { type: "response", id, ok: true, result };
    setTimeout(() => this.emit("data", Buffer.from(JSON.stringify(frame) + "\n")), 10);
  }
  destroy() {
    if (!this.destroyed) open--;
    this.destroyed = true;
  }
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(console, "error").mockImplementation(() => {});
  owner = 42;
  peak = open = 0;
  killed = [];
  mocks.spawn.mockImplementation(() => {
    const child = Object.assign(new EventEmitter(), {
      stdout: new PassThrough(), stderr: new PassThrough(), pid: 42, exitCode: null, signalCode: null,
      kill(signal: string) { killed.push(signal); child.emit("exit", 0); },
    });
    return child;
  });
  mocks.connect.mockImplementation(() => new FakeSocket());
  mocks.execFile.mockImplementation((_file, _args, _options, callback) =>
    callback(null, { stdout: "42 1 123 0.1\n43 42 21 3.2" }));
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.clearAllMocks();
});

it("runs the full timeline with a partial fake implementation, without opening sockets", async () => {
  const started = performance.now();
  const result = run();
  await vi.runAllTimersAsync();
  const runData = await result;
  expect(performance.now() - started).toBeGreaterThanOrEqual(32_000);
  expect(mocks.spawn).toHaveBeenCalledWith(broker.entry, ["--socket", box.socket], expect.objectContaining({ env: box.env }));
  expect(mocks.connect.mock.calls.every(([path]) => path === box.socket)).toBe(true);
  expect(runData.loadMethods).toEqual(["broker.status"]);
  expect(normalize([runData])).toMatchObject({
    startup: { firstStatusMs: 11, cliReadyMs: 11 },
    latency: {
      "broker.status": { p95: 10 },
      "thread.list": { unsupported: expect.stringContaining("30 fixture sessions") },
      "session.list": { unsupported: expect.stringContaining("METHOD_NOT_FOUND") },
    },
    idle: { rssKiB: { median: 144 }, rssKiBPerMin: 0 },
    load: { calls: 300, peakRssKiB: 144, callsPerSec: 300 },
    postLoad: { rssKiB: 144 }, writes: { calls: 2 },
  });
  expect(peak).toBe(3);
  expect(open).toBe(0);
  expect(killed).toEqual(["SIGTERM"]);
});

it("rejects a foreign status PID and only stops the owned child", async () => {
  owner = 43;
  const rejected = expect(run()).rejects.toThrow(/Expected healthy broker.status for owned PID 42/u);
  await vi.runAllTimersAsync();
  await rejected;
  expect(killed).toEqual(["SIGTERM"]);
  expect(open).toBe(0);
  expect(mocks.execFile).not.toHaveBeenCalled();
});

it("includes the command, early exit and child log in the startup failure", async () => {
  mocks.spawn.mockImplementationOnce(() => {
    const child = Object.assign(new EventEmitter(), {
      stdout: new PassThrough(), stderr: new PassThrough(), pid: 42, exitCode: null as number | null,
      signalCode: null,
    });
    setTimeout(() => {
      child.stderr.write("unknown argument --socket");
      child.exitCode = 2;
      child.emit("exit", 2);
    }, 2);
    return child;
  });
  const rejected = expect(run()).rejects.toThrow(/rust startup failed.*fake-broker.*exit code 2.*unknown argument --socket/su);
  await vi.runAllTimersAsync();
  await rejected;
  expect(open).toBe(0);
});

it("reports a rejected handshake without pretending idle or load ran", async () => {
  class NoStatus extends FakeSocket {
    override write() {
      const error = { code: "METHOD_NOT_FOUND", message: "no status" };
      this.emit("data", Buffer.from(JSON.stringify({ type: "response", id: 1, ok: false, error }) + "\n"));
    }
  }
  mocks.connect.mockImplementation(() => new NoStatus());
  const result = run();
  await vi.runAllTimersAsync();
  const reason = { unsupported: "broker.status rejected: METHOD_NOT_FOUND: no status" };
  expect(await result).toMatchObject({ startup: reason, idle: reason, load: reason, writes: reason });
  expect(mocks.execFile).not.toHaveBeenCalled();
  expect(open).toBe(0);
});
