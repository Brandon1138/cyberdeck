import * as fs from "node:fs/promises";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createHash } from "node:crypto";
import { afterEach, expect, it, vi } from "vitest";
import * as atomic from "../../src/persistence/atomic-private-file.js";
import * as privateFiles from "../../src/persistence/private-files.js";
import { ArtifactStore } from "../../src/persistence/artifact-store.js";
import { StrigoiPackets } from "../../src/persistence/strigoi-packets.js";
import { StrigoiSourceArchive } from "../../src/persistence/strigoi-source-archive.js";
import { identity } from "../orchestration/strigoi-admission-fixture.js";
vi.mock("node:fs/promises", async original => ({ ...await original<typeof import("node:fs/promises")>() }));
const roots: string[] = [];
afterEach(async () => { vi.restoreAllMocks(); await Promise.all(roots.splice(0).map(root => rm(root, { recursive: true, force: true }))); });
async function fixture() {
  const root = await mkdtemp(join(tmpdir(), "strigoi-index-")); roots.push(root);
  const packets = new StrigoiPackets(new ArtifactStore(root)), archive = new StrigoiSourceArchive(root, packets);
  const capture = (id = "original") => archive.capture("turn", id, "Retained original", [identity.sessionId]);
  return { root, packets, archive, capture, journal: `${archive.path}l` };
}

it("verifies all journal bytes but parses only new links across 64/256/1024 captures", async () => {
  const f = await fixture(); const write = atomic.writeAtomicPrivateFile, open = fs.open;
  const parse = vi.spyOn(JSON, "parse");
  let bytesRead = 0, linksParsed = 0;
  const writes: Array<{ path: string; bytes: number }> = [];
  vi.spyOn(atomic, "writeAtomicPrivateFile").mockImplementation(async (path, body, beforeRename) => {
    writes.push({ path, bytes: Buffer.byteLength(body) });
    await write(path, body, beforeRename);
  });
  vi.spyOn(fs, "open").mockImplementation(async (path, flags, mode) => {
    const handle = await open(path, flags, mode);
    if (path === f.journal && flags === "r") {
      handle.readFile = async () => { throw new Error("Unbounded source journal read"); };
      const read = handle.read.bind(handle);
      handle.read = (async (...args: Parameters<typeof read>) => {
        const block = await read(...args);
        bytesRead += block.bytesRead;
        return block;
      }) as typeof read;
    }
    return handle;
  });
  for (let n = 0; n < 1024; n++) {
    bytesRead = 0;
    parse.mockClear();
    await f.capture(`original-${n}`);
    expect(bytesRead).toBeGreaterThanOrEqual((await fs.stat(f.journal)).size);
    linksParsed += parse.mock.calls.filter(([body]) => typeof body === "string" && body.startsWith('{"previous":')).length;
    if ([64, 256, 1024].includes(n + 1)) {
      expect(linksParsed).toBe(n + 1);
      bytesRead = 0;
      expect(await f.archive.list()).toHaveLength(n + 1);
      expect(bytesRead).toBe(0);
      expect(writes.filter(w => w.path === f.archive.path)).toHaveLength(1);
      expect(writes.filter(w => w.path === f.journal)).toHaveLength(1); // initial empty journal only
      expect(writes.filter(w => w.path.endsWith(".head")).every(w => w.bytes < 128)).toBe(true);
    }
  }
  const reopened = new StrigoiSourceArchive(f.root, f.packets);
  expect(await reopened.list()).toHaveLength(1024);
  expect((await reopened.pins()).has(identity.sessionId)).toBe(true);
}, 120000);

it.each(["journal-missing", "head-missing", "journal-marker-missing", "base-marker-missing", "torn", "truncate", "rewrite"])("fences initialized %s and permits explicit restoration/reverification", async damage => {
  const f = await fixture(); await f.capture("first"); await f.capture("second");
  const original = await readFile(f.journal, "utf8"), head = await readFile(`${f.journal}.head`, "utf8");
  const baseMarker = await readFile(`${f.archive.path}.initialized`, "utf8");
  if (damage === "journal-missing") await rm(f.journal);
  if (damage === "head-missing") await rm(`${f.journal}.head`);
  if (damage === "journal-marker-missing") await rm(`${f.journal}.initialized`);
  if (damage === "base-marker-missing") await rm(`${f.archive.path}.initialized`);
  if (damage === "torn") await writeFile(f.journal, original.slice(0, -1));
  if (damage === "truncate") await writeFile(f.journal, original.split("\n")[0] + "\n");
  if (damage === "rewrite") await writeFile(f.journal, original.replace("first", "other"));
  await expect(f.archive.list()).rejects.toThrow("STRIGOI_");
  await expect(f.capture("later")).rejects.toThrow("STRIGOI_");
  await writeFile(f.journal, original); await writeFile(`${f.journal}.head`, head);
  await writeFile(`${f.journal}.initialized`, "1\n"); await writeFile(`${f.archive.path}.initialized`, baseMarker);
  expect(await f.archive.list()).toHaveLength(2);
  await f.packets.verify(await f.archive.list());
});

it.each(["append-sync", "append-close", "head-sync"])("propagates %s ambiguity and confirms visible records before retry success", async failure => {
  const f = await fixture(); await f.capture("first");
  const oldHead = await readFile(`${f.journal}.head`, "utf8");
  const append = privateFiles.openPrivateAppendFile, write = atomic.writeAtomicPrivateFile;
  const appendSpy = vi.spyOn(privateFiles, "openPrivateAppendFile").mockImplementation(async path => {
    const file = await append(path);
    if (failure === "append-sync" && path === f.journal) vi.spyOn(file, "sync").mockRejectedValueOnce(new Error("index fsync uncertain"));
    if (failure === "append-close" && path === f.journal) {
      const close = file.close.bind(file);
      vi.spyOn(file, "close").mockImplementationOnce(async () => { await close(); throw new Error("index fsync uncertain"); });
    }
    return file;
  });
  const headSpy = vi.spyOn(atomic, "writeAtomicPrivateFile").mockImplementation(async (path, body, beforeRename) => {
    await write(path, body, beforeRename); if (failure === "head-sync" && path === `${f.journal}.head`) throw new Error("index fsync uncertain");
  });
  await expect(f.capture("second")).rejects.toThrow("index fsync uncertain");
  if (failure !== "head-sync") expect(await readFile(`${f.journal}.head`, "utf8")).toBe(oldHead);
  appendSpy.mockRestore(); headSpy.mockRestore();
  expect(await f.archive.list()).toHaveLength(2); // conservative visible tail is pinned
  const confirm = vi.spyOn(atomic, "syncPrivateFile").mockRejectedValueOnce(new Error("verification sync failed"));
  await expect(f.archive.confirm()).rejects.toThrow("verification sync failed");
  confirm.mockRejectedValueOnce(new Error("replay sync failed"));
  await expect(f.capture("second")).rejects.toThrow("replay sync failed"); confirm.mockRestore();
  await f.archive.confirm();
  await f.capture("second");
  expect(await new StrigoiSourceArchive(f.root, f.packets).list()).toHaveLength(2);
});

it("extends a pre-existing v1 snapshot without replacing originals", async () => {
  const f = await fixture(), refs = await f.packets.copy({ kind: "turn", id: "legacy", revision: "1" }, "Original legacy text", [identity.sessionId]);
  const body = JSON.stringify({ schemaVersion: 1, sources: refs, sha256: createHash("sha256").update(JSON.stringify(refs)).digest("hex") }) + "\n";
  await atomic.writeAtomicPrivateFile(f.archive.path, body); await atomic.writeAtomicPrivateFile(`${f.archive.path}.initialized`, "1\n");
  await f.capture("new");
  expect(await readFile(f.archive.path, "utf8")).toBe(body);
  expect(await f.archive.list()).toHaveLength(2); await f.packets.verify(await f.archive.list());
});


it.each([false, true])("rejects a prefix overwrite during append before publishing a new durable head (rehashed=%s)", async rehashed => {
  const f = await fixture(); await f.capture("first");
  const head = await readFile(`${f.journal}.head`, "utf8");
  const original = await readFile(f.journal, "utf8"), open = privateFiles.openPrivateAppendFile;
  let injected = false;
  vi.spyOn(privateFiles, "openPrivateAppendFile").mockImplementation(async path => {
    const file = await open(path);
    if (path === f.journal) {
      const write = file.writeFile.bind(file);
      vi.spyOn(file, "writeFile").mockImplementation(async (...args) => {
        injected = true;
        let replacement = original.replace("first", "other");
        if (rehashed) {
          const entry = JSON.parse(replacement);
          entry.sha256 = createHash("sha256").update(JSON.stringify({ previous: entry.previous, sources: entry.sources })).digest("hex");
          replacement = JSON.stringify(entry) + "\n";
        }
        expect(Buffer.byteLength(replacement)).toBe(Buffer.byteLength(original));
        await writeFile(path, replacement);
        return write(...args);
      });
    }
    return file;
  });
  await expect(f.capture("second")).rejects.toThrow("STRIGOI_CORRUPT_PINS");
  expect(injected).toBe(true);
  expect(await readFile(`${f.journal}.head`, "utf8")).toBe(head);
  await expect(f.archive.list()).rejects.toThrow("STRIGOI_CORRUPT_PINS");
  await expect(new StrigoiSourceArchive(f.root, f.packets).list()).rejects.toThrow("STRIGOI_CORRUPT_PINS");
});

it("does not let a returned source list mutate retained archive projections", async () => {
  const f = await fixture(); await f.capture("first");
  const sources = await f.archive.list(); sources[0]!.id = "forged"; sources[0]!.sessionIds!.length = 0;
  expect(await f.archive.list()).toEqual(await new StrigoiSourceArchive(f.root, f.packets).list());
  expect((await f.archive.pins()).has(identity.sessionId)).toBe(true);
});

it("selects isolated pins and duplicate keys without cloning the source list", async () => {
  const f = await fixture(); await f.capture("first");
  const clone = vi.spyOn(globalThis, "structuredClone");
  expect(await f.archive.pins(["unrelated"])).toEqual(new Set());
  expect(await f.archive.pins(["unrelated", identity.sessionId])).toEqual(new Set([identity.sessionId]));
  const pins = await f.archive.pins();
  (pins as Set<string>).clear();
  expect(await f.archive.pins()).toEqual(new Set([identity.sessionId]));
  await f.capture("first");
  expect(JSON.stringify(clone.mock.calls)).not.toContain("coverageSourceId");
  expect(await f.archive.list()).toHaveLength(1);
});

it("refuses to acknowledge a lost append even if the previous chain is still valid", async () => {
  const f = await fixture(); await f.capture("first");
  const original = await readFile(f.journal), head = await readFile(`${f.journal}.head`);
  const open = privateFiles.openPrivateAppendFile;
  vi.spyOn(privateFiles, "openPrivateAppendFile").mockImplementation(async path => {
    const file = await open(path);
    if (path === f.journal) {
      const write = file.writeFile.bind(file);
      vi.spyOn(file, "writeFile").mockImplementation(async (...args) => {
        await write(...args);
        await writeFile(path, original);
      });
    }
    return file;
  });
  await expect(f.capture("second")).rejects.toThrow("STRIGOI_CORRUPT_PINS");
  expect(await readFile(`${f.journal}.head`)).toEqual(head);
  expect(await f.archive.list()).toHaveLength(1);
});

it("detects an initialized empty journal disappearing at open", async () => {
  const f = await fixture(), append = privateFiles.openPrivateAppendFile;
  vi.spyOn(privateFiles, "openPrivateAppendFile").mockImplementation(async path => {
    if (path === f.journal) throw new Error("first append failed");
    return append(path);
  });
  await expect(f.capture()).rejects.toThrow("first append failed");
  expect(await readFile(f.journal, "utf8")).toBe("");
  const open = fs.open;
  vi.spyOn(fs, "open").mockImplementation(async (...args) => {
    if (args[0] === f.journal && args[1] === "r") await rm(f.journal);
    return open(...args);
  });
  await expect(f.archive.list()).rejects.toThrow("STRIGOI_MISSING_PIN_INDEX");
});

it("revalidates a restored source journal after append open repairs its permissions", async () => {
  const f = await fixture();
  await f.capture("first");
  await fs.chmod(f.journal, 0o644);
  await f.capture("second");
  expect((await fs.stat(f.journal)).mode & 0o777).toBe(0o600);
  expect((await f.archive.list()).map(ref => ref.id)).toEqual(["first", "second"]);
});

it("does not append a stale source link after a competing link lands during open", async () => {
  const f = await fixture();
  await f.capture("first");
  const first = await readFile(f.journal), head = await readFile(`${f.journal}.head`);
  await f.capture("competing");
  const competing = await readFile(f.journal);
  await writeFile(f.journal, first);
  await writeFile(`${f.journal}.head`, head);
  const append = privateFiles.openPrivateAppendFile;
  vi.spyOn(privateFiles, "openPrivateAppendFile").mockImplementation(async path => {
    const handle = await append(path);
    if (path === f.journal) await fs.appendFile(path, competing.subarray(first.length), { flush: true });
    return handle;
  });
  await expect(f.capture("ours")).rejects.toThrow("Journal changed before append");
  expect(await readFile(f.journal)).toEqual(competing);
  expect((await f.archive.list()).map(ref => ref.id)).toEqual(["first", "competing"]);
});

it("refuses to publish a source head if the journal changes during head sync", async () => {
  const f = await fixture();
  await f.capture("first");
  const first = await readFile(f.journal), head = await readFile(`${f.journal}.head`);
  const open = fs.open;
  let injected = false;
  vi.spyOn(fs, "open").mockImplementation(async (...args) => {
    const file = await open(...args);
    if (String(args[0]).startsWith(`${f.journal}.head.`) && args[1] === "wx") {
      const sync = file.sync.bind(file);
      vi.spyOn(file, "sync").mockImplementationOnce(async () => {
        await sync();
        await writeFile(f.journal, first, { flush: true });
        injected = true;
      });
    }
    return file;
  });
  await expect(f.capture("ours")).rejects.toThrow("Journal changed before publication");
  expect(injected).toBe(true);
  expect(await readFile(`${f.journal}.head`)).toEqual(head);
  expect((await f.archive.list()).map(ref => ref.id)).toEqual(["first"]);
});
