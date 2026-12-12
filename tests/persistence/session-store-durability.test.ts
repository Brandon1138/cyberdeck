import { mkdtemp, readFile, readdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { compactSessionCatalog } from "../../scripts/compact-session-catalog.js";
import type { SessionRecord } from "../../src/domain/session.js";
import { SessionStore } from "../../src/persistence/session-store.js";

const io = vi.hoisted(() => ({ events: [] as string[], fail: "", full: false }));
vi.mock("node:fs/promises", async importOriginal => {
  const fs = await importOriginal<typeof import("node:fs/promises")>();
  function step(event: string) {
    io.events.push(event);
    if (io.fail === event) throw new Error("injected " + event);
  }
  return {
    ...fs,
    async statfs(...args: Parameters<typeof fs.statfs>) {
      const result = await fs.statfs(...args);
      return io.full ? { ...result, bavail: 0n } : result;
    },
    async rename(...args: Parameters<typeof fs.rename>) {
      step("rename");
      return fs.rename(...args);
    },
    async open(...args: Parameters<typeof fs.open>) {
      const handle = await fs.open(...args);
      const path = String(args[0]);
      const target = path.endsWith("/sessions") ? "directory" : path.includes(".compact-") ? "temp" : "catalog";
      const sync = handle.sync.bind(handle);
      handle.sync = async () => {
        step("sync " + target);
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
  io.full = false;
});
afterEach(async () => { await rm(directory, { recursive: true, force: true }); });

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
