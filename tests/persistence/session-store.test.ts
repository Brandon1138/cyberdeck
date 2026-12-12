import { appendFile, mkdir, mkdtemp, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import type { SessionRecord } from "../../src/domain/session.js";
import { retainStartupThreads } from "../../src/orchestration/startup-thread-retention.js";
import { compactSessionCatalog } from "../../scripts/compact-session-catalog.js";
import { tryAcquireFileLock } from "../../src/persistence/journal-exclusivity.js";
import { SessionStore } from "../../src/persistence/session-store.js";

const directories: string[] = [];

afterEach(async () => {
  await Promise.all(directories.splice(0).map((directory) => rm(directory, { recursive: true, force: true })));
});

function record(overrides: Partial<SessionRecord> = {}): SessionRecord {
  return {
    id: "11111111-1111-4111-8111-111111111111",
    provider: "codex",
    model: "gpt-5.6-sol",
    effort: "high",
    cwd: "/repo/one",
    detached: true,
    sandbox: "read-only",
    executor: "host",
    kind: "worker",
    name: "Durable task",
    createdAt: "2026-07-22T10:00:00.000Z",
    updatedAt: "2026-07-22T10:01:00.000Z",
    meaningfulUpdatedAt: "2026-07-22T10:01:00.000Z",
    executionState: "active",
    attachmentState: "detached",
    pid: 4321,
    exitCode: null,
    childIds: [],
    attentionState: "done",
    latestPreview: "The durable result.",
    ...overrides,
  };
}

describe("SessionStore", () => {
  it.each([undefined, "assistant", "prompt", "none"] as const)("preserves preview provenance across restart, including legacy omission (%s)", async (latestPreviewKind) => {
    const directory = await mkdtemp(join(tmpdir(), "cyberdeck-session-store-")); directories.push(directory);
    const snapshot = record(latestPreviewKind === undefined ? {} : { latestPreviewKind });
    await new SessionStore(directory).put(snapshot);
    expect(await new SessionStore(directory).load()).toEqual([snapshot]);
  });
  it.each([undefined, true, false])("round-trips the optional Codex actor-marker fact (%s)", async codexActorMarker => {
    const directory = await mkdtemp(join(tmpdir(), "cyberdeck-session-store-"));
    directories.push(directory);
    const snapshot = record(codexActorMarker === undefined ? {} : { codexActorMarker });
    await new SessionStore(directory).put(snapshot);
    expect(await new SessionStore(directory).load()).toEqual([snapshot]);
  });

  it("replays the latest durable thread snapshot and deletion tombstones", async () => {
    const directory = await mkdtemp(join(tmpdir(), "cyberdeck-session-store-"));
    directories.push(directory);
    const store = new SessionStore(directory);

    await store.put(record());
    await store.put(record({ name: "Renamed", pinned: true, displayOrder: 0 }));
    expect(await store.load()).toEqual([record({ name: "Renamed", pinned: true, displayOrder: 0 })]);

    await store.delete(record().id);
    expect(await store.load()).toEqual([]);
  });

  it("round-trips the sanitized launch record so inspection survives a restart", async () => {
    const directory = await mkdtemp(join(tmpdir(), "cyberdeck-session-store-"));
    directories.push(directory);
    const store = new SessionStore(directory);
    const launched = record({
      launchRecord: {
        mode: "launch",
        transport: "pty",
        resolvedAt: "2026-07-25T10:00:00.000Z",
        executable: "codex",
        args: ["--no-alt-screen", "-C", "/repo/one"],
        cwd: "/repo/one",
        cyberdeckEnv: { CYBERDECK_PROCESS_ROLE: "worker" },
        inheritedEnvCount: 42,
        truncated: false,
      },
    });

    await store.put(launched);

    expect(await store.load()).toEqual([launched]);
  });

  it("compacts the catalog down to the retained threads", async () => {
    const directory = await mkdtemp(join(tmpdir(), "cyberdeck-session-store-"));
    directories.push(directory);
    const store = new SessionStore(directory);
    const retired = record({ id: "22222222-2222-4222-8222-222222222222", name: "Retired" });

    await store.put(record());
    await store.put(retired);
    await store.put(record({ name: "Renamed" }));
    await store.compact([record({ name: "Renamed" })]);

    expect(await store.load()).toEqual([record({ name: "Renamed" })]);
    // Retention would otherwise only append tombstones; compaction is what shrinks the file.
    const lines = (await readFile(join(directory, "sessions", "catalog.jsonl"), "utf8"))
      .split("\n")
      .filter((line) => line !== "");
    expect(lines).toHaveLength(1);
  });

  it("keeps the previous catalog when a compaction cannot be written", async () => {
    const directory = await mkdtemp(join(tmpdir(), "cyberdeck-session-store-"));
    directories.push(directory);
    const store = new SessionStore(directory);
    await store.put(record());

    await expect(store.compact([record({ executionState: "bogus" as never })])).rejects.toThrow();
    expect(await store.load()).toEqual([record()]);
  });

  it("refuses to persist a launch record that is not bounded", async () => {
    const directory = await mkdtemp(join(tmpdir(), "cyberdeck-session-store-"));
    directories.push(directory);
    const store = new SessionStore(directory);
    const unbounded = record({
      launchRecord: {
        mode: "launch",
        transport: "pty",
        resolvedAt: "2026-07-25T10:00:00.000Z",
        executable: "codex",
        args: Array.from({ length: 400 }, () => "-c"),
        cwd: "/repo/one",
        cyberdeckEnv: {},
        inheritedEnvCount: 0,
        truncated: false,
      },
    });

    await expect(store.put(unbounded)).rejects.toThrow();
    expect(await store.load()).toEqual([]);
  });
});

async function fixture() {
  const directory = await mkdtemp(join(tmpdir(), "catalog-growth-"));
  directories.push(directory);
  await mkdir(join(directory, "sessions"), { mode: 0o700 });
  const store = new SessionStore(directory);
  return { directory, store, path: store.path };
}

const large = record({
  providerInstructions: "保持 ".repeat(4000).trim(),
  launchRecord: {
    mode: "launch", transport: "pty", resolvedAt: "2026-07-25T10:00:00.000Z",
    executable: "codex", args: ["--no-alt-screen", "long argument".repeat(200)],
    cwd: "/repo/one", cyberdeckEnv: {}, inheritedEnvCount: 42, truncated: false,
  },
});

function legacy(snapshot = large): string {
  return JSON.stringify({
    recordType: "session.snapshot", eventId: snapshot.id, persistedAt: snapshot.updatedAt, record: snapshot,
  }) + "\n";
}

it("bounds a 10k-update storm at the production floor and preserves the latest complete record", async () => {
  const { directory, store, path } = await fixture();
  await store.put(large);
  const original = await stat(path);
  const payload = "x".repeat(7000);
  for (let i = 0; i < 10_000; i++) {
    await store.put({ ...large, latestPreview: payload + i });
  }
  const after = await stat(path);
  expect(after.ino).not.toBe(original.ino);
  expect(after.size).toBeLessThanOrEqual(64 * 1024 * 1024);
  expect(await new SessionStore(directory).load()).toEqual([{ ...large, latestPreview: payload + 9999 }]);
}, 300_000);

it("seeds dedup from inline legacy data, serializes duplicate puts and clears hashes on deletion", async () => {
  const { directory, path, store } = await fixture();
  await writeFile(path, legacy());
  const loaded = await store.load();
  expect(loaded).toEqual([large]);
  loaded[0]!.childIds.push(large.id);
  const original = await stat(path, { bigint: true });
  await Promise.all([store.put(large), store.put(large)]);
  expect((await stat(path, { bigint: true })).mtimeNs).toBe(original.mtimeNs);
  expect(await readFile(path, "utf8")).toBe(legacy());
  const updated = { ...large, name: "new" };
  await Promise.all([store.put(updated), store.put(updated)]);
  const lines = (await readFile(path, "utf8")).trim().split("\n");
  expect(lines).toHaveLength(2);
  expect(lines[1]).not.toContain("保持");
  expect(lines[1]).not.toContain("long argument");
  expect(await new SessionStore(directory).load()).toEqual([updated]);
  await Promise.all([store.delete(large.id), store.put(updated)]);
  expect(await new SessionStore(directory).load()).toEqual([updated]);
  expect((await readFile(path, "utf8")).trim().split("\n").at(-1)).toContain("保持");
});

it("tracks field changes independently, clears omissions and makes rewrites self-contained", async () => {
  const { directory, store, path } = await fixture();
  const resumed = { ...large, launchRecord: { ...large.launchRecord!, mode: "resume" as const } };
  const replaced = { ...resumed, providerInstructions: "different" };
  await store.put(large);
  await store.put(resumed);
  await store.put(replaced);
  const rows = (await readFile(path, "utf8")).trim().split("\n");
  expect(rows[1]).not.toContain("保持");
  expect(rows[1]).toContain("resume");
  expect(rows[2]).toContain("different");
  expect(rows[2]).not.toContain("long argument");
  expect(await new SessionStore(directory).load()).toEqual([replaced]);
  await store.compact(await store.load());
  const compacted = await readFile(path, "utf8");
  expect(compacted.trim().split("\n")).toHaveLength(1);
  expect(compacted).not.toContain("sha256");
  await new SessionStore(directory).put(replaced);
  expect(await readFile(path, "utf8")).toBe(compacted);
  expect(await new SessionStore(directory).load()).toEqual([replaced]);
  await store.put(record());
  expect(await store.load()).toEqual([record()]);
});

it("rejects orphaned, mismatched, cross-session and unknown-version rows", async () => {
  const { store, path } = await fixture();
  await store.put(large);
  await store.put({ ...large, name: "changed" });
  const [first, second] = (await readFile(path, "utf8")).trim().split("\n") as [string, string];
  const otherId = "22222222-2222-4222-8222-222222222222";
  for (const data of [
    second, first.replace('"schemaVersion":2', '"schemaVersion":3'),
    first.replace("保持", "変更") + "\n" + second,
    first + "\n" + second.replace(large.id, otherId),
    first + "\n" + JSON.stringify({ recordType: "session.deleted", eventId: large.id,
      sessionId: large.id, persistedAt: large.createdAt }) + "\n" + second,
  ]) {
    await writeFile(path, data + "\n");
    await expect(store.load()).rejects.toThrow("Invalid session catalog record");
  }
});

it("revalidates before dedup after external edits and refuses stale retention rewrites", async () => {
  const { store, path } = await fixture();
  await store.put(large);
  const original = await readFile(path, "utf8");
  await writeFile(path, original.replace("Durable task", "Foreign task"));
  await store.put(large);
  expect(await store.load()).toEqual([large]);
  await writeFile(path + ".replacement", legacy(record()));
  await rename(path + ".replacement", path);
  await expect(store.compact([large])).rejects.toThrow("Session catalog changed");
  expect(await store.load()).toEqual([record()]);
  await rm(path);
  await store.put(record());
  expect(await store.load()).toEqual([record()]);
  await appendFile(path, "broken\n");
  await expect(store.put(record())).rejects.toThrow("Invalid session catalog record");
});

it("removes a torn suffix before another append, even when it splits a UTF-8 character", async () => {
  const { store, path } = await fixture();
  await store.put(large);
  await appendFile(path, Buffer.from('{"name":"保持').subarray(0, -1));
  expect(await store.load()).toEqual([large]);
  const next = { ...large, name: "resumed" };
  await store.put(next);
  expect(await store.load()).toEqual([next]);
});

it("compacts bloated startup without expiry and leaves evidence holds untouched", async () => {
  const { store, path } = await fixture();
  await writeFile(path, legacy().repeat(10));
  const ports = { catalog: store, scoutReports: { remove: async () => {} }, claudeBindings: { dropClaudeBinding: async () => {} } };
  const policy = { keepPinned: true, maxAgeDays: null, maxThreads: null };
  await retainStartupThreads({ ...ports, skipDestructiveRetention: true }, policy);
  expect(await readFile(path, "utf8")).toBe(legacy().repeat(10));
  expect(await retainStartupThreads(ports, policy)).toEqual([large]);
  expect((await readFile(path, "utf8")).trim().split("\n")).toHaveLength(1);
  expect(await store.load()).toEqual([large]);
});

it("refuses a held broker lock, streams legacy input, counts committed lines and releases on failure", async () => {
  const { directory, store, path } = await fixture();
  const source = legacy().repeat(11) + legacy(record()) + "partial";
  await writeFile(path, source);
  const unlock = await tryAcquireFileLock(join(directory, "broker.lock.sqlite"));
  expect(unlock).toBeDefined();
  try {
    await expect(compactSessionCatalog(directory)).rejects.toThrow("Broker lock held");
    expect(await readFile(path, "utf8")).toBe(source);
  } finally { unlock!(); }
  await appendFile(path, "\n");
  await expect(compactSessionCatalog(directory)).rejects.toThrow("line 13");
  expect(await readFile(path, "utf8")).toBe(source + "\n");
  await writeFile(path, source);
  const result = await compactSessionCatalog(directory);
  expect(result).toEqual({
    before: { lines: 12, bytes: Buffer.byteLength(source) },
    after: { lines: 1, bytes: (await stat(path)).size },
  });
  expect((await stat(path)).mode & 0o777).toBe(0o600);
  expect(await store.load()).toEqual([record()]);
});

it("orders rewrites between updates and keeps caller mutations out of the queue", async () => {
  const { directory, store } = await fixture();
  const next = { ...large, name: "queued", childIds: [] as string[] };
  const writes = [store.put(large), store.compactCurrentCatalog(), store.put(next)];
  next.name = "caller change";
  next.childIds.push(large.id);
  await Promise.all(writes);
  const reopened = new SessionStore(directory);
  expect(await reopened.load()).toStrictEqual([{ ...large, name: "queued" }]);
  await reopened.put(record());
  expect(await reopened.load()).toStrictEqual([record()]);
});
