import * as fs from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import * as atomic from "../../src/persistence/atomic-private-file.js";
import * as privateFiles from "../../src/persistence/private-files.js";
import { withBindingAuthority } from "../../src/persistence/binding-authority.js";
import { StrigoiStore } from "../../src/persistence/strigoi-store.js";
import { fixture } from "../orchestration/strigoi-admission-fixture.js";

vi.mock("node:fs/promises", async original => ({ ...await original<typeof import("node:fs/promises")>() }));
const roots: string[] = [];
afterEach(async () => {
  vi.restoreAllMocks();
  for (const root of roots.splice(0)) await fs.rm(root, { recursive: true, force: true });
});

async function directory() {
  const root = await fs.mkdtemp(join(tmpdir(), "strigoi-repair-"));
  roots.push(root);
  return root;
}

async function secondRevision(torn = true) {
  const root = await directory(), store = new StrigoiStore(root), other = new StrigoiStore(await directory());
  const state = fixture().state(), next = { ...state, revision: 2 };
  for (const writer of [store, other]) await writer.compareAndSwap(0, "activate", state);
  await other.compareAndSwap(1, "external", next);
  const complete = await fs.readFile(other.path, "utf8");
  const tail = complete.split("\n")[1]!;
  if (torn) await fs.appendFile(store.path, tail);
  const checkDisk = async (suffix = "") => {
    expect(await fs.readFile(store.path, "utf8")).toBe(complete + suffix);
    expect(await store.read()).toEqual(next);
    expect(await new StrigoiStore(root).read()).toEqual(next);
    const files = await fs.readdir(dirname(store.path));
    expect(files.filter(name => name.endsWith(".pending"))).toEqual([]);
    const quarantines = files.filter(name => name.startsWith("records.jsonl.tail-"));
    expect(quarantines).toHaveLength(torn ? 1 : 0);
    if (!torn) return;
    const body = await fs.readFile(join(dirname(store.path), quarantines[0]!), "utf8");
    expect(JSON.parse(body)).toEqual({ encoding: "base64", bytes: Buffer.from(tail).toString("base64") });
  };
  return { root, store, next, checkDisk, competingRow: tail + "\n" };
}

it("rechecks the resident revision when a reentrant read refreshes the tail during quarantine", async () => {
  const { root, store, next, checkDisk } = await secondRevision();
  const write = atomic.writeAtomicPrivateFile;
  vi.spyOn(atomic, "writeAtomicPrivateFile").mockImplementationOnce(async (path, body) => {
    expect(path.startsWith(store.path + ".tail-")).toBe(true);
    await write(path, body);
    await fs.appendFile(store.path, "\nnew-tail");
    expect((await store.read()).revision).toBe(2);
  });
  await expect(withBindingAuthority(root, () => store.compareAndSwap(1, "ours", next)))
    .rejects.toMatchObject({ code: "STRIGOI_REVISION_CONFLICT" });
  await checkDisk("new-tail");
});

it("preserves a resident commit synced during repair temp sync", async () => {
  const { store, next, checkDisk } = await secondRevision();
  const open = fs.open;
  let injected = false;
  vi.spyOn(fs, "open").mockImplementation(async (...args) => {
    const file = await open(...args);
    const path = String(args[0]);
    if (path.startsWith(store.path + ".") && path.endsWith(".pending") && !path.includes(".tail-")) {
      const sync = file.sync.bind(file);
      vi.spyOn(file, "sync").mockImplementationOnce(async () => {
        await sync();
        const external = await open(store.path, "a");
        try { await external.writeFile("\n"); await external.sync(); } finally { await external.close(); }
        injected = true;
      });
    }
    return file;
  });
  await expect(store.compareAndSwap(1, "ours", next)).rejects.toMatchObject({ code: "STRIGOI_REVISION_CONFLICT" });
  expect(injected).toBe(true);
  await checkDisk();
});

it.each([true, false])("rechecks the selected revision at append open (torn tail: %s)", async torn => {
  const { store, next, checkDisk, competingRow } = await secondRevision(torn);
  const open = privateFiles.openPrivateAppendFile;
  vi.spyOn(privateFiles, "openPrivateAppendFile").mockImplementationOnce(async path => {
    expect(path).toBe(store.path);
    const handle = await open(path);
    await fs.appendFile(path, competingRow, { flush: true });
    return handle;
  });
  await expect(store.compareAndSwap(1, "ours", next)).rejects.toMatchObject({ code: "STRIGOI_REVISION_CONFLICT" });
  await checkDisk();
});
