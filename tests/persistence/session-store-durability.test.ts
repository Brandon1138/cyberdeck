import { appendFile, chmod, mkdtemp, open, readFile, readdir, rename, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { compactSessionCatalog } from "../../scripts/compact-session-catalog.js";
import { SessionRegistry } from "../../src/broker/session-registry.js";
import { BrokerRuntimeConfigSchema } from "../../src/config.js";
import type { SessionRecord } from "../../src/domain/session.js";
import { retainStartupThreads } from "../../src/orchestration/startup-thread-retention.js";
import { SessionStore } from "../../src/persistence/session-store.js";
import { WorkerTurnObservationAdapter } from "../../src/runtime/worker-turn-observation-adapter.js";

const io = vi.hoisted(() => ({
  events: [] as string[], fail: "", cleanupFailure: "", full: false, spaceChecks: 0,
  duringSync: undefined as (() => Promise<void>) | undefined,
  beforeWrite: undefined as (() => Promise<void>) | undefined,
  beforeSpaceCheck: undefined as (() => Promise<void>) | undefined,
}));
vi.mock("node:fs/promises", async importOriginal => {
  const fs = await importOriginal<typeof import("node:fs/promises")>();
  function step(event: string) {
    io.events.push(event);
    if (io.fail === event) throw new Error("injected " + event);
  }
  return {
    ...fs,
    async statfs(...args: Parameters<typeof fs.statfs>) {
      io.spaceChecks++;
      await io.beforeSpaceCheck?.();
      const result = await fs.statfs(...args);
      return io.full ? { ...result, bavail: 0n } : result;
    },
    async rename(...args: Parameters<typeof fs.rename>) {
      step("rename");
      return fs.rename(...args);
    },
    async rm(...args: Parameters<typeof fs.rm>) {
      if (String(args[0]).includes(".compact-") && io.cleanupFailure === "rm") {
        step("rm temp");
        throw Object.assign(new Error("injected temp rm"), { code: "EIO" });
      }
      return fs.rm(...args);
    },
    async open(...args: Parameters<typeof fs.open>) {
      const path = String(args[0]);
      const target = path.endsWith("/sessions") ? "directory" : path.includes(".compact-") ? "temp" : "catalog";
      if (target === "temp" && io.fail === "full temp") {
        throw Object.assign(new Error("injected full temp"), { code: "ENOSPC" });
      }
      const handle = await fs.open(...args);
      if (target === "temp" && io.cleanupFailure === "close") {
        const close = handle.close.bind(handle);
        handle.close = async () => { await close(); throw new Error("injected temp close"); };
      }
      if (target === "catalog" && args[1] === "a") {
        const write = handle.writeFile.bind(handle);
        handle.writeFile = async (...values) => {
          const action = io.beforeWrite;
          io.beforeWrite = undefined;
          await action?.();
          return write(...values);
        };
      }
      const sync = handle.sync.bind(handle);
      handle.sync = async () => {
        step("sync " + target);
        const action = io.duringSync;
        io.duringSync = undefined;
        await action?.();
        await sync();
      };
      return handle;
    },
  };
});

const record: SessionRecord = {
  id: "11111111-1111-4111-8111-111111111111", provider: "codex", cwd: "/repo",
  executor: "host", detached: true, sandbox: "read-only", childIds: [],
  createdAt: "2026-07-22T10:00:00.000Z", updatedAt: "2026-07-22T10:01:00.000Z",
  executionState: "active", attachmentState: "detached", pid: 4321, exitCode: null,
};
let directory: string;
let store: SessionStore;
beforeEach(async () => {
  directory = await mkdtemp(join(tmpdir(), "catalog-durability-"));
  store = new SessionStore(directory);
  io.events.length = 0;
  io.fail = "";
  io.cleanupFailure = "";
  io.full = false;
  io.spaceChecks = 0;
  io.duringSync = undefined;
  io.beforeWrite = undefined;
  io.beforeSpaceCheck = undefined;
});
afterEach(async () => {
  vi.restoreAllMocks();
  await rm(directory, { recursive: true, force: true });
});

it("syncs before acknowledging each mutation and fences rename with temp and directory sync", async () => {
  await store.put(record);
  expect(io.events).toEqual(["sync catalog", "sync directory"]);
  io.events.length = 0;
  await store.put(record);
  expect(io.events).toEqual([]);
  await store.compact([record]);
  expect(io.events).toEqual(["sync temp", "rename", "sync directory"]);
  io.events.length = 0;
  await store.delete(record.id);
  expect(io.events).toEqual(["sync catalog"]);
});

it("never acknowledges a visible but unsynced append as a duplicate", async () => {
  io.fail = "sync catalog";
  await expect(store.put(record)).rejects.toThrow("injected sync catalog");
  await expect(store.put(record)).rejects.toThrow("injected sync catalog");
  io.fail = "";
  await store.put(record);
  expect(io.events).toEqual(["sync catalog", "sync catalog", "sync catalog", "sync directory"]);
  expect((await readFile(store.path, "utf8")).trim().split("\n")).toHaveLength(1);
});

it.each(["sync temp", "rename", "space"])("keeps the previous file and cleans temporary files on %s failure", async fail => {
  await store.put(record);
  await store.put({ ...record, name: "latest" });
  const original = await readFile(store.path, "utf8");
  io.events.length = 0;
  io.full = fail === "space";
  io.fail = fail;
  await expect(compactSessionCatalog(directory)).rejects.toThrow(io.full ? "Insufficient disk space" : "injected " + fail);
  if (io.full) expect(io.events).toEqual([]);
  expect(await readFile(store.path, "utf8")).toBe(original);
  expect(await readdir(dirname(store.path))).toEqual(["catalog.jsonl"]);
});

it("fails acknowledgement after a directory sync failure and resyncs on retry", async () => {
  await store.put(record);
  io.fail = "sync directory";
  await expect(store.compact([record])).rejects.toThrow("injected sync directory");
  io.fail = "";
  io.events.length = 0;
  await store.put(record);
  expect(io.events).toEqual(["sync catalog", "sync directory"]);
  expect(await store.load()).toEqual([record]);
});

const cancelled: SessionRecord = {
  ...record, executionState: "cancelled", attentionState: "stopped", exitCode: -1,
  generation: 1, recoveryProcessGroup: 4321,
};
const receipt: SessionRecord = {
  ...cancelled, retirementObservation: {
    generation: 1, pid: 4321, processGroup: 4321, observedAt: record.updatedAt, kind: "host-process-group-absent",
  },
};
function startup(catalog: SessionStore) {
  return retainStartupThreads({
    catalog, scoutReports: { remove: vi.fn() }, claudeBindings: { dropClaudeBinding: vi.fn() },
  }, { keepPinned: true, maxAgeDays: null, maxThreads: null });
}
async function recover(catalog: SessionStore, recoveredSessions: SessionRecord[], absent = false) {
  const registry = new SessionRegistry({
    recoveredSessions, store: catalog, adapters: {}, journal: { append: async () => {} },
    hostProcessGroupAbsent: () => absent,
    config: BrokerRuntimeConfigSchema.parse({}), sessionRuntimeFactory: vi.fn(),
    workerTurnObservation: new WorkerTurnObservationAdapter(),
  });
  await registry.ready();
  return registry;
}

async function editInPlace(from: string, to: string) {
  const bytes = await readFile(store.path);
  const offset = bytes.indexOf(from);
  expect(offset).toBeGreaterThan(0);
  expect(Buffer.byteLength(to)).toBe(Buffer.byteLength(from));
  const file = await open(store.path, "r+");
  try {
    await file.write(to, offset);
    await file.sync();
  } finally { await file.close(); }
}

it.each(["before write", "during sync", "receipt key"])("rejects retirement after an edit to its own append (%s)", async phase => {
  const a = { ...cancelled, providerInstructions: "prompt-one" };
  await store.put(a);
  const registry = await recover(store, await store.load(), true);
  const change = () => editInPlace("prompt-one", "prompt-two");
  if (phase === "before write") io.beforeWrite = change;
  else if (phase === "during sync") io.duringSync = change;
  else io.duringSync = () => editInPlace("retirementObservation", "retirementObservatioX");
  await expect(registry.residentRetirement(a.id, 1)).rejects.toThrow("Session catalog changed");
  if (phase === "receipt key") expect(await readFile(store.path, "utf8")).toContain("retirementObservatioX");
  expect(await new SessionStore(directory).load()).toEqual([phase === "receipt key" ? a : {
    ...a, providerInstructions: "prompt-two",
  }]);
  expect(await registry.residentRetirement(a.id, 1)).toBe("confirmed");
  expect(await new SessionStore(directory).load()).toEqual([registry.get(a.id)]);
});

it("keeps checking the preceding references during an inline refresh", async () => {
  const a = { ...cancelled, providerInstructions: "prompt-one" };
  await store.put(a);
  for (let i = 0; i < 8; i++) await store.put({ ...a, latestPreview: "x".repeat(70_000) + i });
  const before = await readFile(store.path, "utf8");
  expect(before.match(/prompt-one/g)).toHaveLength(1);
  io.beforeWrite = () => editInPlace("prompt-one", "prompt-two");
  await expect(store.put({ ...receipt, providerInstructions: "prompt-one" })).rejects.toThrow("Session catalog changed");
  expect(await readFile(store.path, "utf8")).toBe(before.replace("prompt-one", "prompt-two"));
});

it("never retracts a concurrent suffix on failed append verification", async () => {
  await store.put(cancelled);
  const other = { ...cancelled, id: "22222222-2222-4222-8222-222222222222" };
  const row = JSON.stringify({ recordType: "session.snapshot", eventId: other.id,
    persistedAt: other.createdAt, record: other }) + "\n";
  io.duringSync = () => appendFile(store.path, row);
  await expect(store.put(receipt)).rejects.toThrow("Session catalog changed");
  expect(await new SessionStore(directory).load()).toEqual([receipt, other]);
});

it.each(["retirement", "duplicate", "rename"])("rejects %s after reassignment between inline source and receipt", async action => {
  const a = { ...cancelled, providerInstructions: "prompt-one" };
  const b = { ...cancelled, id: "22222222-2222-4222-8222-222222222222", providerInstructions: "prompt-two" };
  const observed = { ...receipt, providerInstructions: a.providerInstructions };
  await store.put(a);
  await store.put(b);
  await store.put(observed);
  const registry = await recover(store, await store.load());
  io.beforeWrite = () => editInPlace(b.id, a.id);
  await store.put({ ...record, id: "33333333-3333-4333-8333-333333333333" });
  await expect(new SessionStore(directory).load()).rejects.toThrow("Invalid session catalog record at line 3");
  const before = await readFile(store.path);
  const operation = action === "retirement" ? registry.residentRetirement(a.id, 1)
    : store.put(action === "duplicate" ? observed : { ...observed, name: "renamed" });
  await expect(operation).rejects.toThrow("Invalid session catalog record at line 3");
  expect(await readFile(store.path)).toEqual(before);
});

it("revalidates A before dedup and reference after a same-size edit during B sync", async () => {
  const a = { ...record, providerInstructions: "prompt-one" };
  const b = { ...record, id: "22222222-2222-4222-8222-222222222222" };
  await store.put(a);
  io.duringSync = async () => {
    const file = await open(store.path, "r+");
    try {
      const offset = (await readFile(store.path)).indexOf("prompt-one");
      expect(offset).toBeGreaterThan(0);
      await file.write("prompt-two", offset);
      await file.sync();
    } finally { await file.close(); }
  };
  await store.put(b);
  expect(await new SessionStore(directory).load()).toEqual([{ ...a, providerInstructions: "prompt-two" }, b]);
  await store.put(a);
  expect.soft(await new SessionStore(directory).load()).toEqual([a, b]);
  const renamed = { ...a, name: "renamed" };
  await store.put(renamed);
  expect(await new SessionStore(directory).load()).toEqual([renamed, b]);
});

it("detects a later row reassigned to A inside another write before its first stat", async () => {
  const a = { ...record, providerInstructions: "prompt-one" };
  const b = { ...record, id: "22222222-2222-4222-8222-222222222222", providerInstructions: "prompt-two" };
  const c = { ...record, id: "33333333-3333-4333-8333-333333333333" };
  await store.put(a);
  await store.put(b);
  io.beforeWrite = async () => {
    const bytes = await readFile(store.path, "utf8");
    await writeFile(store.path, bytes.replace(b.id, a.id));
  };
  await store.put(c);
  const renamed = { ...a, name: "must restore original instructions" };
  await store.put(renamed);
  expect(await new SessionStore(directory).load()).toEqual([renamed, c]);
});

it("checks earlier inline fields when the latest row contains references", async () => {
  const a = { ...record, providerInstructions: "prompt-one" };
  const renamed = { ...a, name: "uses reference" };
  await store.put(a);
  await store.put(renamed);
  io.beforeWrite = async () => {
    const bytes = await readFile(store.path, "utf8");
    await writeFile(store.path, bytes.replace("prompt-one", "prompt-two"));
  };
  await store.put({ ...record, id: "22222222-2222-4222-8222-222222222222" });
  await expect(store.put(renamed)).rejects.toThrow("Invalid session catalog record");
});

it.each(["sync catalog", "sync directory"])("fences recovered retirement after failed %s", async fail => {
  await store.put(cancelled);
  io.fail = fail;
  const mutation = fail === "sync catalog" ? store.put(receipt) : store.compact([receipt]);
  await expect(mutation).rejects.toThrow("injected " + fail);
  const bytes = await readFile(store.path);
  io.events.length = 0;
  const reopened = new SessionStore(directory);
  const records = await startup(reopened);
  expect(records).toEqual([receipt]);
  const registry = await recover(reopened, records);
  expect(io.events).toEqual([]);
  await expect(registry.residentRetirement(record.id, 1)).rejects.toThrow("injected " + fail);
  expect(io.events.at(-1)).toBe(fail);
  io.fail = "";
  io.events.length = 0;
  expect(await registry.residentRetirement(record.id, 1)).toBe("confirmed");
  await reopened.put(receipt);
  expect(io.events).toEqual(["sync catalog", "sync directory"]);
  expect(await readFile(store.path)).toEqual(bytes);
});

it("rejects replacement during the first duplicate sync after restart", async () => {
  await store.put(record);
  const reopened = new SessionStore(directory);
  await reopened.load();
  io.duringSync = async () => {
    await writeFile(store.path + ".other", "");
    await rename(store.path + ".other", store.path);
  };
  await expect(reopened.put(record)).rejects.toThrow("Session catalog changed");
  expect(await reopened.load()).toEqual([]);
});

async function addHistoryAboveFloor() {
  const row = JSON.stringify({
    recordType: "session.snapshot", eventId: cancelled.id, persistedAt: cancelled.createdAt,
    record: { ...cancelled, latestPreview: "x".repeat(1024 * 1024) },
  }) + "\n";
  for (let i = 0; i < 64; i++) await appendFile(store.path, row);
  expect((await stat(store.path)).size).toBeGreaterThan(64 * 1024 * 1024);
}

it.each(["assignProject", "delete"])("keeps published %s successful when temp removal would fail", async action => {
  const survivor = { ...cancelled, id: "22222222-2222-4222-8222-222222222222" };
  await store.put(survivor);
  await addHistoryAboveFloor();
  const registry = await recover(store, await store.load());
  io.events.length = 0;
  io.cleanupFailure = "rm";
  if (action === "delete") {
    await registry.delete(record.id);
    expect(registry.list()).toEqual([survivor]);
  } else {
    await registry.assignProject(record.id, "/new");
    expect(registry.get(record.id).projectRoot).toBe("/new");
  }
  expect(io.events).toEqual(["sync temp", "rename", "sync directory"]);
  expect(await new SessionStore(directory).load()).toEqual(registry.list());
}, 60_000);

it("keeps publication and sync results independent of temp cleanup errors", async () => {
  const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
  await store.put(record);
  io.fail = "rename";
  io.cleanupFailure = "rm";
  await expect(store.compact([cancelled])).rejects.toThrow("injected rename");
  io.fail = "sync directory";
  io.cleanupFailure = "close";
  await expect(store.compact([cancelled])).rejects.toThrow("injected sync directory");
  io.fail = "";
  await store.compact([receipt]);
  expect(await new SessionStore(directory).load()).toEqual([receipt]);
  expect(warn).toHaveBeenCalled();
});

it.each(["assignProject", "delete"])("keeps registry and disk aligned on low-space %s above 64 MiB", async action => {
  const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
  const survivor = { ...cancelled, id: "22222222-2222-4222-8222-222222222222" };
  await store.put(survivor);
  await addHistoryAboveFloor();
  const registry = await recover(store, await store.load());
  io.full = true;
  if (action === "delete") {
    await registry.delete(record.id);
    expect(registry.list()).toEqual([survivor]);
  } else {
    await registry.assignProject(record.id, "/new");
    expect(registry.get(record.id).projectRoot).toBe("/new");
  }
  expect(await new SessionStore(directory).load()).toEqual(registry.list());
  await registry.rename(survivor.id, "still writable");
  expect(io.spaceChecks).toBe(1);
  expect(warn).toHaveBeenCalledTimes(1);
  expect(warn).toHaveBeenCalledWith(expect.stringMatching(/compaction deferred/i));
  expect(await new SessionStore(directory).load()).toEqual(registry.list());
  io.full = false;
  vi.spyOn(performance, "now").mockReturnValue(performance.now() + 61_000);
  io.events.length = 0;
  await registry.rename(survivor.id, "space restored");
  expect(io.events).toEqual(["sync temp", "rename", "sync directory"]);
  expect((await stat(store.path)).size).toBeLessThan(2 * 1024 * 1024);
  expect(await new SessionStore(directory).load()).toEqual(registry.list());
}, 60_000);

it("defers optional no-expiry startup compaction on low space", async () => {
  const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
  const active = { ...record, providerInstructions: "x".repeat(9000) };
  await store.put(active);
  const history = (await readFile(store.path, "utf8")).repeat(6);
  await writeFile(store.path, history);
  io.full = true;
  expect(await startup(new SessionStore(directory))).toEqual([active]);
  expect(warn).toHaveBeenCalledWith(expect.stringMatching(/compaction deferred/i));
  expect(await readFile(store.path, "utf8")).toBe(history);
  await expect(store.compact([active])).rejects.toThrow("Insufficient disk space");
});

it("defers ENOSPC creating a temp file but propagates source changes and sync errors at startup", async () => {
  const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
  await store.put(record);
  const history = (await readFile(store.path, "utf8")).repeat(6);
  await writeFile(store.path, history);
  io.fail = "full temp";
  expect(await startup(new SessionStore(directory))).toEqual([record]);
  expect(warn).toHaveBeenCalledTimes(1);
  expect(await readFile(store.path, "utf8")).toBe(history);
  io.fail = "sync temp";
  await expect(startup(new SessionStore(directory))).rejects.toThrow("injected sync temp");
  io.full = true;
  io.beforeSpaceCheck = async () => appendFile(store.path, "\n");
  await expect(startup(new SessionStore(directory))).rejects.toThrow("Session catalog changed");
  io.beforeSpaceCheck = undefined;
  io.full = false;
  io.fail = "sync directory";
  await expect(startup(new SessionStore(directory))).rejects.toThrow("injected sync directory");
  expect(warn).toHaveBeenCalledTimes(1);
});

it("keeps the original project on a failed automatic rename before publication", async () => {
  await store.put(cancelled);
  await addHistoryAboveFloor();
  const registry = await recover(store, await store.load());
  io.fail = "rename";
  await expect(registry.assignProject(record.id, "/new")).rejects.toThrow("injected rename");
  expect(registry.get(record.id).projectRoot).toBeUndefined();
  expect((await new SessionStore(directory).load())[0]!.projectRoot).toBeUndefined();
}, 60_000);

it.each([0o644, 0o600])("repairs legacy modes on the first identical put without appending (mode %i)", async mode => {
  await store.put(record);
  const before = await readFile(store.path);
  await chmod(dirname(store.path), 0o755);
  await chmod(store.path, mode);
  const reopened = new SessionStore(directory);
  await reopened.load();
  await reopened.put(record);
  expect.soft((await stat(dirname(store.path))).mode & 0o7777).toBe(0o700);
  expect((await stat(store.path)).mode & 0o7777).toBe(0o600);
  expect(await readFile(store.path)).toEqual(before);
});
