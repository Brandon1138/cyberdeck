import { randomUUID } from "node:crypto";
import { appendFileSync } from "node:fs";
import { appendFile, mkdtemp, open, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import type { ActivityInput } from "../../src/domain/agent-activity.js";
import { AgentActivityStore } from "../../src/persistence/agent-activity-store.js";
import { withActivitySink } from "../../src/orchestration/activity-sink.js";

const roots: string[] = [];
const fault = vi.hoisted(() => ({
  rename: undefined as undefined | ((manifest: string) => "before" | "after" | undefined),
  editBeforeWrite: undefined as undefined | (() => Promise<void>), damageChunk: false,
  fail: "", sync: undefined as undefined | (() => Promise<void>),
}));
vi.mock("node:fs/promises", async (importOriginal) => {
  const fs = await importOriginal<typeof import("node:fs/promises")>();
  return { ...fs, rename: async (from: string, to: string) => {
    const at = fault.rename && basename(to) === "activity-health.json" && fault.rename(await fs.readFile(from, "utf8"));
    if (at === "before") throw Object.assign(new Error("ENOSPC"), { code: "ENOSPC" });
    await fs.rename(from, to);
    if (fault.damageChunk && basename(to) === "activity-segment-1.jsonl") {
      await fs.writeFile(to, (await fs.readFile(to, "utf8")).replace("xxxx", "yyyy"));
    }
    if (at === "after") throw new Error("crash-after-rename");
  } };
});
vi.mock("../../src/persistence/private-files.js", async (importOriginal) => {
  const original = await importOriginal<typeof import("../../src/persistence/private-files.js")>();
  return { ...original, openPrivateAppendFile: async (path: string) => {
    const handle = await original.openPrivateAppendFile(path);
    if (fault.editBeforeWrite) {
      const write = handle.writeFile.bind(handle);
      handle.writeFile = async (...args) => { await fault.editBeforeWrite?.(); return write(...args); };
    }
    if (basename(path) === fault.fail) {
      const write = handle.writeFile.bind(handle);
      handle.writeFile = async () => {
        await write("partial");
        throw Object.assign(new Error("ENOSPC"), { code: "ENOSPC" });
      };
    }
    if (fault.sync) {
      const sync = handle.sync.bind(handle);
      handle.sync = async () => { await fault.sync?.(); await sync(); };
    }
    return handle;
  } };
});
afterEach(async () => {
  fault.rename = undefined; fault.sync = undefined; fault.fail = "";
  fault.editBeforeWrite = undefined; fault.damageChunk = false;
  for (const root of roots.splice(0)) await rm(root, { recursive: true, force: true });
});
async function directory() {
  const root = await mkdtemp(join(tmpdir(), "activity-segments-"));
  roots.push(root);
  return root;
}

const epoch = Date.parse("2026-09-01T00:00:00.000Z");
const id = randomUUID();
function input(i: number): ActivityInput {
  return { schemaVersion: 1, eventId: randomUUID(), sourceKey: `coordination:audit:${i}`, runId: id,
    workerId: id, sessionId: id, observedAt: new Date(epoch + i).toISOString(),
    kind: "worker.control", operation: "control", provenance: "broker", coverage: "complete-for-source",
    outcome: "observed", payloadRef: "x".repeat(300) };
}
async function seed(root: string, count: number) {
  const file = await open(join(root, "activity.jsonl"), "wx", 0o600);
  try {
    let batch = "";
    for (let sequence = 1; sequence <= count; sequence++) {
      batch += JSON.stringify({ ...input(sequence), sequence }) + "\n";
      if (sequence % 1000 === 0 || sequence === count) { await file.writeFile(batch); batch = ""; }
    }
    await file.sync();
  } finally { await file.close(); }
}
const options = { maxBytes: 256 * 1024, maxAgeMs: 100, now: () => epoch + 100 };
const manifest = async (root: string) => JSON.parse(await readFile(join(root, "activity-health.json"), "utf8"));

it.each(["before", "after"] as const)("resumes migration %s manifest rename without losing legacy health or duplicating rows", async (phase) => {
  const root = await directory();
  await seed(root, 30);
  await writeFile(join(root, "activity-health.json"), JSON.stringify({ dropped: 7, sequence: 20 }));
  fault.rename = body => JSON.parse(body).sealed.length ? phase : undefined;
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow(phase === "before" ? "ENOSPC" : "crash-after-rename");
  const original = join(root, "activity.jsonl"), first = join(root, "activity-segment-1.jsonl");
  const inode = (await stat(first)).ino;
  expect((await stat(original)).size).toBeGreaterThan(0);
  fault.rename = undefined;
  const store = await AgentActivityStore.open(root, options);
  try {
    expect((await stat(first)).ino).toBe(inode);
    await expect(stat(original)).rejects.toMatchObject({ code: "ENOENT" });
    expect(store.health()).toMatchObject({ retained: 30, dropped: 7 });
    expect((await store.read(id)).map(e => e.sequence)).toEqual(Array.from({ length: 30 }, (_, i) => i + 1));
    expect((await store.append(input(31))).sequence).toBe(31);
  } finally { await store.close(); }
});

it.each(["before", "after"] as const)("restarts %s prefix rename with exactly the published losses and no stale files", async (phase) => {
  const root = await directory();
  await seed(root, 30);
  const store = await AgentActivityStore.open(root, { ...options, now: () => epoch + 112 });
  fault.rename = body => JSON.parse(body).through === 11 ? phase : undefined;
  await expect(store.append(input(31))).rejects.toThrow(phase === "before" ? "ENOSPC" : "crash-after-rename");
  await store.close(); fault.rename = undefined;
  const reopened = await AgentActivityStore.open(root, options);
  try {
    const dropped = phase === "before" ? 0 : 11;
    expect(reopened.health()).toMatchObject({ dropped, retained: 30 - dropped });
    expect((await reopened.readSession(id))[0]!.sequence).toBe(dropped + 1);
    expect((await stat(join(root, "activity-retired.bin"))).size).toBe(dropped * 64);
    expect((await readdir(root)).includes("activity-segment-1.jsonl")).toBe(phase === "before");
    expect((await reopened.append(input(31))).sequence).toBe(31);
  } finally { await reopened.close(); }
});

it("recovers a partial ENOSPC ledger write without retiring the uncommitted prefix", async () => {
  const root = await directory();
  const store = await AgentActivityStore.open(root, { ...options, now: () => epoch + 103 });
  await store.append(input(1));
  fault.fail = "activity-retired.bin";
  await expect(store.append(input(4))).rejects.toMatchObject({ code: "ENOSPC" });
  fault.fail = "";
  expect(store.health().uncertain).toBe(true);
  expect((await store.read(id)).map(e => e.sequence)).toEqual([1]);
  expect((await stat(join(root, "activity-retired.bin"))).size).toBe(0);
  await store.append(input(4));
  expect(store.health()).toMatchObject({ dropped: 2, retained: 1, uncertain: false });
  await store.close();
  const reopened = await AgentActivityStore.open(root, options);
  expect(reopened.health()).toMatchObject({ dropped: 2, retained: 1 });
  await reopened.close();
});

it("keeps torn bytes, counts the failed frame once across a second crash, and resumes the same sequence", async () => {
  const root = await directory(), store = await AgentActivityStore.open(root, options);
  await store.append(input(1));
  fault.fail = "activity.jsonl";
  await expect(store.append(input(2))).rejects.toThrow("ENOSPC");
  await store.close(); fault.fail = "";
  fault.rename = body => JSON.parse(body).torn ? "after" : undefined;
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("crash-after-rename");
  fault.rename = undefined;
  const reopened = await AgentActivityStore.open(root, options);
  expect(reopened.health()).toMatchObject({ dropped: 1, retained: 1 });
  const evidence = (await readdir(root)).filter(name => name.startsWith("activity-torn-tail-"));
  expect(evidence).toHaveLength(1);
  expect(await readFile(join(root, evidence[0]!), "utf8")).toBe("partial");
  expect((await reopened.append(input(2))).sequence).toBe(2);
  await reopened.close();
});

it("refuses a torn sealed segment and detects same-length external edits before appending", async () => {
  const root = await directory();
  await seed(root, 12);
  const store = await AgentActivityStore.open(root, options);
  const tail = join(root, `activity-segment-${(await manifest(root)).active}.jsonl`);
  await writeFile(tail, (await readFile(tail, "utf8")).replace("xxxx", "yyyy"));
  await expect(store.append(input(13))).rejects.toThrow("ACTIVITY_JOURNAL_CHANGED");
  await store.close();
  await appendFile(join(root, "activity-segment-1.jsonl"), "torn");
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ACTIVITY_SEGMENT_CONFLICT");
});

it("holds concurrent duplicates, export and health behind successful fsync", async () => {
  const root = await directory(), store = await AgentActivityStore.open(root, options);
  const record = vi.fn(), sink = withActivitySink(store, { record, health: () => ({}) });
  let arrive!: () => void, release!: () => void;
  const arrived = new Promise<void>(resolve => { arrive = resolve; });
  const blocked = new Promise<void>(resolve => { release = resolve; });
  fault.sync = async () => { arrive(); await blocked; };
  const event = input(1), done = vi.fn();
  const writes = Promise.all([sink.append(event), sink.append(event)]).then(done);
  await arrived;
  expect(done).not.toHaveBeenCalled(); expect(record).not.toHaveBeenCalled();
  expect(store.health().retained).toBe(0);
  release(); await writes;
  expect(done.mock.calls[0]![0].map((e: { sequence: number }) => e.sequence)).toEqual([1, 1]);
  expect(record).toHaveBeenCalledTimes(1);
  await store.close();
});

it("expires exactly one row per append at 140k rows without copying the retained segments", async () => {
  const root = await directory(), count = 140_000;
  await seed(root, count);
  const before = (await stat(join(root, "activity.jsonl"))).size;
  let tick = 0;
  const retention = { maxAgeMs: 100, maxBytes: 2 ** 31, now: () => epoch + 100 + tick };
  const opened = performance.now();
  const store = await AgentActivityStore.open(root, retention);
  const migration = performance.now() - opened;
  const files = (await readdir(root)).filter(name => name.endsWith(".jsonl")).sort();
  const snapshot = () => Promise.all(files.map(async name => {
    const s = await stat(join(root, name));
    return [s.ino, s.size, s.mtimeMs];
  }));
  const original = await snapshot();
  const elapsed: number[] = [];
  for (tick = 2; tick <= 17; tick++) {
    const start = performance.now();
    await store.append(input(count + tick - 1));
    elapsed.push(performance.now() - start);
    expect(store.health()).toMatchObject({ dropped: tick - 1, retained: count });
  }
  const updated = await snapshot();
  expect(updated.map(row => row[0])).toEqual(original.map(row => row[0]));
  const changed = updated.filter((row, i) => row[2] !== original[i]![2] || row[1] !== original[i]![1]);
  expect(changed.length).toBeLessThanOrEqual(1);
  expect((await store.read(id, 0, 1))[0]!.sequence).toBe(17);
  expect((await store.readSession(id, count, 16)).at(-1)?.sequence).toBe(count + 16);
  expect(store.health().journalBytes - before).toBeLessThan(16 * 1024);
  const steady = performance.now();
  tick = 17;
  await store.append(input(count + 17));
  const steadyMs = performance.now() - steady;
  await store.close();
  const restart = performance.now();
  const reopened = await AgentActivityStore.open(root, retention);
  const restartMs = performance.now() - restart;
  const storeHealth = reopened.health();
  expect(storeHealth).toMatchObject({ dropped: 16, retained: count + 1 });
  expect((await reopened.read(id, 0, 1))[0]!.sequence).toBe(17);
  await reopened.close();
  if (process.env.W9_METRICS) console.log({ before, segments: files.length, changed: changed.length,
    migration, elapsed, steadyMs, restartMs, ...storeHealth });
}, 120_000);

it("fails closed on a missing manifest without deleting segments or truncating retirement evidence", async () => {
  const root = await directory();
  await seed(root, 30);
  const store = await AgentActivityStore.open(root, { ...options, now: () => epoch + 102 });
  await store.append(input(31)); await store.close();
  const ledger = join(root, "activity-retired.bin"), segment = join(root, "activity-segment-1.jsonl");
  const proof = await readFile(ledger), original = await readFile(segment);
  await rm(join(root, "activity-health.json"));
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ACTIVITY_MANIFEST_MISSING");
  expect(await readFile(ledger)).toEqual(proof);
  expect(await readFile(segment)).toEqual(original);
});

it("charges unreclaimed bytes, actual SQLite pages and retired fingerprints under byte pressure", async () => {
  const root = await directory(), retention = { ...options, maxBytes: 32 * 1024 };
  const store = await AgentActivityStore.open(root, retention);
  const check = async (recorder: AgentActivityStore) => {
    const names = (await readdir(root)).filter(name =>
      name.endsWith(".jsonl") || name === "activity-retired.bin" || name === "activity-index.sqlite");
    const sizes = await Promise.all(names.map(async name => (await stat(join(root, name))).size));
    const total = sizes.reduce((n, size) => n + size, 0), health = recorder.health();
    expect(total).toBe(health.journalBytes + health.indexBytes);
    expect(total).toBeLessThanOrEqual(retention.maxBytes);
  };
  try {
    for (let i = 1; i <= 55; i++) {
      await store.append(input(i));
      if (i % 5 === 0) await check(store);
    }
    const { dropped, retained } = store.health();
    expect(dropped).toBeGreaterThan(0);
    expect(dropped + retained).toBe(55);
    expect((await stat(join(root, "activity-retired.bin"))).size).toBe(dropped * 64);
  } finally { await store.close(); }
  const recovered = await AgentActivityStore.open(root, retention);
  try {
    await check(recovered);
    expect((await recovered.readSession(id))[0]!.sequence).toBe(recovered.health().dropped + 1);
  } finally { await recovered.close(); }
});

it("protects the pinned boundary inside a partially expired segment until release", async () => {
  const root = await directory();
  const worker = randomUUID();
  let time = epoch;
  const store = await AgentActivityStore.open(root, { ...options, now: () => time });
  await store.append(input(1)); await store.append({ ...input(2), runId: worker }); await store.append(input(3));
  await store.pin(worker, true);
  time = epoch + 105;
  await store.append(input(10));
  expect(store.health()).toMatchObject({ dropped: 1, retained: 3, pinned: 1 });
  expect((await store.read(worker))[0]!.sequence).toBe(2);
  await store.close();
  const recovered = await AgentActivityStore.open(root, { ...options, now: () => time });
  try {
    await recovered.append(input(11));
    expect(recovered.health()).toMatchObject({ dropped: 1, retained: 4 });
    await recovered.pin(worker, false); await recovered.append(input(12));
    expect(recovered.health()).toMatchObject({ dropped: 3, retained: 3 });
    expect((await recovered.readSession(id)).map(e => e.sequence)).toEqual([4, 5, 6]);
  } finally { await recovered.close(); }
});

it("rejects a changed retirement log even when its length matches the checkpoint", async () => {
  const root = await directory();
  const store = await AgentActivityStore.open(root, { ...options, now: () => epoch + 102 });
  await store.append(input(1)); await store.append(input(2)); await store.close();
  const path = join(root, "activity-retired.bin"), bytes = await readFile(path);
  bytes[0] = bytes[0]! ^ 1;
  await writeFile(path, bytes);
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ACTIVITY_RETIREMENT_CONFLICT");
  expect(await readFile(path)).toEqual(bytes);
});

it("preserves pinned segment zero when its sealed entry is missing", async () => {
  const root = await directory(), retention = { ...options, maxBytes: 128 * 1024 };
  const store = await AgentActivityStore.open(root, retention);
  await store.pin(id, true);
  for (let i = 1; i <= 3; i++) await store.append(input(i));
  await store.close();
  const original = join(root, "activity.jsonl"), bytes = await readFile(original);
  const state = await manifest(root);
  expect(state).toMatchObject({ active: 3, sequence: 2, through: 0, sealed: [{ id: 0, last: 2 }] });
  await writeFile(join(root, "activity-health.json"), JSON.stringify({ ...state, sealed: [] }));
  await expect(AgentActivityStore.open(root, retention)).rejects.toThrow("ACTIVITY_UNEXPECTED_SEGMENT");
  expect(await readFile(original)).toEqual(bytes);
  expect((await manifest(root)).dropped).toBe(0);
});

it("refuses to delete changed bytes after a committed retirement", async () => {
  const root = await directory();
  await seed(root, 30);
  const store = await AgentActivityStore.open(root, { ...options, now: () => epoch + 112 });
  fault.rename = body => JSON.parse(body).through === 11 ? "after" : undefined;
  await expect(store.append(input(31))).rejects.toThrow("crash-after-rename");
  await store.close(); fault.rename = undefined;
  const path = join(root, "activity-segment-1.jsonl");
  const changed = (await readFile(path, "utf8")).replace("xxxx", "yyyy");
  await writeFile(path, changed);
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ACTIVITY_UNEXPECTED_SEGMENT");
  expect(await readFile(path, "utf8")).toBe(changed);
});

it("refuses to overwrite a nonempty future segment during rotation", async () => {
  const root = await directory(), retention = { ...options, maxBytes: 128 * 1024 };
  const store = await AgentActivityStore.open(root, retention);
  try {
    await store.append(input(1)); await store.append(input(2));
    const path = join(root, "activity-segment-3.jsonl");
    await writeFile(path, "unexplained evidence");
    await expect(store.append(input(3))).rejects.toThrow("ACTIVITY_UNEXPECTED_SEGMENT");
    expect(await readFile(path, "utf8")).toBe("unexplained evidence");
  } finally { await store.close(); }
});

it("rejects reads and sealing after a same-size edit inside append", async () => {
  const root = await directory(), retention = { ...options, maxBytes: 128 * 1024 };
  const path = join(root, "activity.jsonl"), store = await AgentActivityStore.open(root, retention);
  try {
    await store.append(input(1));
    const offset = (await readFile(path)).indexOf("xxxx");
    expect(offset).toBeGreaterThan(0);
    fault.editBeforeWrite = async () => {
      const file = await open(path, "r+");
      try { await file.write("yyyy", offset); await file.sync(); } finally { await file.close(); }
    };
    await store.append(input(2));
    fault.editBeforeWrite = undefined;
    await expect.soft(store.read(id)).rejects.toThrow("ACTIVITY_JOURNAL_CHANGED");
    await expect.soft(store.append(input(3))).rejects.toThrow("ACTIVITY_JOURNAL_CHANGED");
    expect(await manifest(root)).toMatchObject({ active: 0, sealed: [] });
  } finally { await store.close(); }
  const recovered = await AgentActivityStore.open(root, retention);
  try { expect(recovered.health().retained).toBe(2); } finally { await recovered.close(); }
});

it("resumes a staged migration with its original target after a cap change", async () => {
  const root = await directory();
  await seed(root, 30);
  fault.rename = body => JSON.parse(body).sealed.length ? "before" : undefined;
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ENOSPC");
  fault.rename = undefined;
  const chunks = (await readdir(root)).filter(name => name.startsWith("activity-segment-")).sort();
  expect(chunks).toHaveLength(6);
  for (let attempt = 0; attempt < 2; attempt++) {
    const store = await AgentActivityStore.open(root);
    try {
      expect((await store.read(id)).map(e => e.sequence)).toEqual(Array.from({ length: 30 }, (_, i) => i + 1));
      expect((await readdir(root)).filter(name => name.startsWith("activity-segment-")).sort()).toEqual(chunks);
    } finally { await store.close(); }
  }
});

it("never lowers a durable high water mark when migrating a truncated legacy file", async () => {
  const root = await directory(), path = join(root, "activity.jsonl");
  await seed(root, 30);
  const bytes = await readFile(path);
  await writeFile(join(root, "activity-health.json"), JSON.stringify({ dropped: 5, sequence: 31 }));
  for (let attempt = 0; attempt < 2; attempt++) {
    await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ACTIVITY_JOURNAL_TRUNCATED");
    expect(await manifest(root)).toMatchObject({ sequence: 31, dropped: 5, active: 0 });
    expect(await readFile(path)).toEqual(bytes);
  }
});

it("retains the original when a legacy frame contains invalid UTF-8", async () => {
  const root = await directory(), path = join(root, "activity.jsonl");
  await seed(root, 30);
  const bytes = await readFile(path);
  bytes[bytes.indexOf("xxxx")] = 0xff;
  await writeFile(path, bytes);
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ACTIVITY_INVALID_UTF8");
  expect(await readFile(path)).toEqual(bytes);
  expect(await manifest(root)).toMatchObject({ active: 0, migrating: true });
});

it("verifies staged bytes before switching away from the original", async () => {
  const root = await directory(), path = join(root, "activity.jsonl");
  await seed(root, 30);
  const bytes = await readFile(path);
  fault.damageChunk = true;
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ACTIVITY_SEGMENT_CONFLICT");
  expect(await readFile(path)).toEqual(bytes);
  expect(await manifest(root)).toMatchObject({ active: 0, migrating: true });
});

it("keeps the legacy original if the staged active chunk changes after the switch", async () => {
  const root = await directory(), path = join(root, "activity.jsonl");
  await seed(root, 30);
  const bytes = await readFile(path);
  fault.rename = body => JSON.parse(body).sealed.length ? "after" : undefined;
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("crash-after-rename");
  fault.rename = undefined;
  const tail = join(root, `activity-segment-${(await manifest(root)).active}.jsonl`);
  await writeFile(tail, (await readFile(tail, "utf8")).replace("xxxx", "yyyy"));
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ACTIVITY_SEGMENT_CONFLICT");
  expect(await readFile(path)).toEqual(bytes);
});

it("keeps a concurrently completed frame while preserving torn evidence", async () => {
  const root = await directory(), path = join(root, "activity.jsonl");
  const frame = JSON.stringify({ ...input(1), sequence: 1 }) + "\n";
  await writeFile(path, frame.slice(0, -2));
  fault.rename = body => {
    if (JSON.parse(body).torn) appendFileSync(path, frame.slice(-2));
    return undefined;
  };
  await expect(AgentActivityStore.open(root, options)).rejects.toThrow("ACTIVITY_JOURNAL_CHANGED");
  expect(await readFile(path, "utf8")).toEqual(frame);
  fault.rename = undefined;
  const repaired = await AgentActivityStore.open(root, options);
  try {
    expect((await repaired.read(id))[0]?.sequence).toBe(1);
    expect(repaired.health().dropped).toBe(0);
  } finally { await repaired.close(); }
});

it("rejects a retirement cursor that hides the entire pinned active file", async () => {
  const root = await directory(), retention = { ...options, maxBytes: 128 * 1024 };
  const path = join(root, "activity.jsonl"), store = await AgentActivityStore.open(root, retention);
  await store.pin(id, true);
  await store.append(input(1)); await store.append(input(2)); await store.noteGap();
  await store.close();
  const original = await readFile(path), state = await manifest(root);
  expect(state).toMatchObject({ sequence: 2, through: 0, active: 0 });
  await writeFile(join(root, "activity-health.json"), JSON.stringify({ ...state, through: 2 }));
  await expect(AgentActivityStore.open(root, retention)).rejects.toThrow("ACTIVITY_MANIFEST_CONFLICT");
  expect(await readFile(path)).toEqual(original);
});
