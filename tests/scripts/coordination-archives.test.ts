import { randomUUID } from "node:crypto";
import { execFile } from "node:child_process";
import { link, lstat, mkdir, mkdtemp, readdir, readFile, rm, symlink, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";
import { afterEach, beforeEach, expect, it } from "vitest";
import { coordinationArchives } from "../../scripts/coordination-archives.js";
import { WorkerCoordinationStore } from "../../src/persistence/worker-coordination-store.js";
import { tryAcquireFileLock } from "../../src/persistence/journal-exclusivity.js";

const journal = "worker-coordination-v1.jsonl";
const archive = () => journal + "." + randomUUID() + ".archive";
const now = new Date().toISOString();
const record = () => JSON.stringify({
  schemaVersion: 1, recordType: "worker-coordination.transaction",
  transactionId: randomUUID(), persistedAt: now,
  receipts: [{ mutationId: "mutation", operation: "register", recordedAt: now, result: "original" }],
}) + "\n";
let root: string, dir: string;
beforeEach(async () => {
  root = await mkdtemp(join(tmpdir(), "coordination-archives-"));
  dir = join(root, "orchestration");
  await mkdir(dir);
});
afterEach(async () => { await rm(root, { recursive: true, force: true }); });

async function snapshot() {
  const paths = (await readdir(root, { recursive: true })).sort();
  return Promise.all(paths.map(async name => {
    const path = join(root, name);
    const info = await lstat(path, { bigint: true });
    return [name, info.ino, info.ctimeNs, info.mtimeNs, info.mode, info.isFile() ? await readFile(path, "utf8") : null];
  }));
}

const cli = (...args: string[]) => promisify(execFile)(process.execPath,
  ["--import", "tsx", "scripts/coordination-archives.ts", ...args]);

it("inventories nested live state and holds legacy, rotated, temporary and unknown names", async () => {
  await mkdir(join(dir, "strigoi"));
  const names = {
    "strigoi/records.jsonl": "live-journal", "bindings.jsonl": "live-journal",
    "worker-coordination-audits-archive.jsonl": "audit-archive",
    "worker-coordination-v1.jsonl.backup-20260919": "backup",
    "worker-coordination-v1.2.jsonl": "rotated-copy",
    [journal + "." + randomUUID() + ".checkpoint"]: "checkpoint-temp",
    [journal + ".invalid.archive"]: "other-archive",
    "custom": "unknown",
  };
  for (const name of Object.keys(names)) await writeFile(join(dir, name), "abc");
  const report = await coordinationArchives(root);
  expect(report.moveCount).toBe(0);
  for (const [name, kind] of Object.entries(names)) {
    expect(report.files).toContainEqual(expect.objectContaining({
      name, kind, bytes: 3, mtime: expect.any(String), action: "keep",
      ...(kind === "live-journal" ? { brokerReference: "yes" } : {}),
    }));
  }
});

it("defaults to read-only dry-run including no SQLite or output directory creation", { timeout: 30_000 }, async () => {
  const copy = archive(), body = record();
  await writeFile(join(dir, copy), body);
  await writeFile(join(dir, journal), body + record());
  const before = await snapshot();
  const report = JSON.parse((await cli("--state-dir", root)).stdout);
  expect(report).toMatchObject({ mode: "dry-run", moveCount: 1, moveBytes: Buffer.byteLength(body) });
  expect(report.files).toContainEqual(expect.objectContaining({
    name: copy, kind: "checkpoint-archive", brokerReference: "no", action: "would-move",
  }));
  expect(await snapshot()).toEqual(before);
});

it("refuses apply while broker holds BEGIN IMMEDIATE", { timeout: 30_000 }, async () => {
  const body = record();
  await writeFile(join(dir, archive()), body);
  await writeFile(join(dir, journal), body);
  const release = await tryAcquireFileLock(join(root, "broker.lock.sqlite"));
  expect(release).toBeDefined();
  try {
    await expect(cli("--state-dir", root, "--apply")).rejects.toThrow("Broker lock held");
    expect(await readdir(dir)).toHaveLength(2);
    expect((await readdir(root)).filter(name => name.startsWith("orchestration-pruned-"))).toEqual([]);
  } finally { release?.(); }
});

it("moves only a real store checkpoint, retaining legacy copies, symlinks and divergent history", async () => {
  const store = new WorkerCoordinationStore(root);
  const controller = { controllerId: "controller", familyId: "family", scope: { kind: "fleet" as const, scopeId: "fleet" } };
  for (let i = 0; i < 10; i++) {
    await store.append({ liveness: [{ controller, state: "connected", observedAt: now, reason: i + "x".repeat(900) }] });
  }
  const original = await readFile(store.path, "utf8");
  await new WorkerCoordinationStore(root, { checkpointBytes: 1 }).load();
  const copy = (await readdir(dir)).find(name => name.endsWith(".archive"))!;
  const live = await readFile(store.path, "utf8");
  const other = archive(), indirect = archive(), backup = journal + ".backup-20260919";
  await writeFile(join(dir, other), record());
  await utimes(join(dir, other), 1, 1);
  await symlink(store.path, join(dir, indirect));
  await writeFile(join(dir, backup), original);
  const before = await lstat(join(dir, copy));
  const result = await coordinationArchives(root, true);
  expect(result.moveCount).toBe(1);
  expect(result.destination).toMatch(/\/orchestration-pruned-/);
  const target = join(result.destination!, copy);
  expect(await readdir(result.destination!)).toEqual([copy]);
  expect((await lstat(target)).ino).toBe(before.ino);
  expect(await readFile(target, "utf8")).toBe(original);
  expect(await readFile(store.path, "utf8")).toBe(live);
  expect((await readdir(dir)).sort()).toEqual([journal, journal + ".lock.sqlite", backup, other, indirect].sort());
  expect((await coordinationArchives(root, true)).moveCount).toBe(0);
});

it("keeps a crash hard link, a newer copy, changed receipts, torn and duplicate records", async () => {
  const body = record(), newer = archive(), alias = archive();
  for (const content of [body.replace("original", "other"), body + "{", body + body]) {
    await writeFile(join(dir, archive()), content);
  }
  await writeFile(join(dir, journal), body);
  await link(join(dir, journal), join(dir, alias));
  await writeFile(join(dir, newer), body);
  await utimes(join(dir, newer), new Date(), new Date(Date.now() + 60_000));
  const report = await coordinationArchives(root, true);
  expect(report.moveCount).toBe(0);
  expect(report.files.find(f => f.name === alias)?.brokerReference).toBe("yes");
  expect(report.destination).toBeNull();
});

it("requires explicit existing state, rejects symlinked orchestration and extra arguments", { timeout: 30_000 }, async () => {
  await expect(cli()).rejects.toThrow("Usage");
  await expect(cli("--state-dir", root, "--apply", "--apply")).rejects.toThrow("Usage");
  await expect(coordinationArchives(join(root, "missing"), true)).rejects.toThrow("ENOENT");
  const second = join(root, "second");
  await mkdir(second);
  await symlink(dir, join(second, "orchestration"));
  await expect(coordinationArchives(second, true)).rejects.toThrow("Expected existing");
  expect(await readdir(second)).toEqual(["orchestration"]);
});

it("holds copies without live authority and with an invalid live suffix", async () => {
  const copy = archive(), body = record();
  await writeFile(join(dir, copy), body);
  expect((await coordinationArchives(root)).moveCount).toBe(0);
  await writeFile(join(dir, journal), body + body);
  expect((await coordinationArchives(root)).moveCount).toBe(0);
  await writeFile(join(dir, journal), body + "{");
  expect((await coordinationArchives(root, true)).moveCount).toBe(0);
  expect(await readFile(join(dir, copy), "utf8")).toBe(body);
});

it("requires both first and latest snapshots to survive", async () => {
  const copy = archive();
  const controller = { controllerId: "owner", familyId: "family", scope: { kind: "fleet", scopeId: "fleet" } };
  const rows = [1, 2, 3].map(i => ({ ...JSON.parse(record()),
    liveness: [{ controller, state: "connected", observedAt: now, reason: String(i) }] }));
  const serialize = (omit: number) => rows.map((row, i) =>
    JSON.stringify(i === omit ? { ...row, liveness: [] } : row) + "\n").join("");
  await writeFile(join(dir, copy), serialize(-1));
  for (const omit of [0, 1, 2]) {
    await writeFile(join(dir, journal), serialize(omit));
    expect((await coordinationArchives(root)).moveCount).toBe(omit === 1 ? 1 : 0);
  }
});

it("releases broker lock on journal contention and rejects indirect lock paths", async () => {
  const path = join(dir, journal + ".lock.sqlite");
  const release = await tryAcquireFileLock(path);
  try {
    await expect(coordinationArchives(root, true)).rejects.toThrow("journal busy");
    const retry = await tryAcquireFileLock(join(root, "broker.lock.sqlite"));
    expect(retry).toBeDefined();
    retry?.();
  } finally { release?.(); }
  await rm(path);
  await symlink(join(root, "broker.lock.sqlite"), path);
  await expect(coordinationArchives(root, true)).rejects.toThrow("Unsafe lock path");
});
