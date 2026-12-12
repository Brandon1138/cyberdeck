import { randomUUID } from "node:crypto";
import * as syncFs from "node:fs";
import * as fs from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SessionRecord } from "../../src/domain/session.js";
import { CodexConversationBindingStore, type CodexConversationBinding } from "../../src/persistence/codex-conversation-bindings.js";
import { CodexConversationDiscovery } from "../../src/persistence/codex-conversation-discovery.js";
import { JsonlOffsetReader } from "../../src/persistence/jsonl-offset-reader.js";
import { ThreadTranscriptStore } from "../../src/persistence/thread-transcript-store.js";
import { CodexProviderAdapter, CodexResumeError } from "../../src/providers/codex.js";
import { codexSessionMarker } from "../../src/providers/codex/native-session-identity.js";

const io = vi.hoisted(() => ({
  reads: [] as string[], sync: [] as string[], active: 0, peak: 0,
  afterRead: undefined as ((path: string) => Promise<void>) | undefined,
  afterStat: undefined as ((path: string) => Promise<void>) | undefined,
}));
vi.mock("node:fs/promises", async original => {
  const actual = await original<typeof import("node:fs/promises")>();
  return { ...actual, lstat: async (...args: Parameters<typeof actual.lstat>) => {
    const result = await actual.lstat(...args);
    await io.afterStat?.(String(args[0]));
    return result;
  }, readFile: async (...args: Parameters<typeof actual.readFile>) => {
    const path = String(args[0]);
    if (!path.includes("/codex-conversations/")) return actual.readFile(...args);
    io.reads.push(path);
    io.peak = Math.max(io.peak, ++io.active);
    try {
      const result = await actual.readFile(...args);
      await io.afterRead?.(path);
      return result;
    } finally { io.active--; }
  } };
});
vi.mock("node:fs", async original => {
  const actual = await original<typeof import("node:fs")>();
  return { ...actual, readFileSync: (...args: Parameters<typeof actual.readFileSync>) => {
    const path = String(args[0]);
    if (path.includes("/codex-conversations/")) io.sync.push(path);
    return actual.readFileSync(...args);
  } };
});

const A = "11111111-1111-4111-8111-111111111111", B = "22222222-2222-4222-8222-222222222222";
const createdAt = "2026-10-13T10:00:00.000Z", cwd = "/fixture";
const input = (sessionId = A) => ({ sessionId, provider: "codex", cwd, createdAt, turnNumber: 1 });
const line = (value: unknown) => JSON.stringify(value) + "\n";
let root: string, sessions: string, day: string, bindings: CodexConversationBindingStore, transcripts: ThreadTranscriptStore;
const pathFor = (id: string) => join(bindings.directory, id + ".json");
const binding = (sessionId = A, nativeSessionId = "native-a"): CodexConversationBinding =>
  ({ sessionId, nativeSessionId, cwd, transcriptPath: join(day, nativeSessionId + ".jsonl") });
const external = (record: CodexConversationBinding) => fs.writeFile(pathFor(record.sessionId), line(record));
const resume = (id = A) => new CodexProviderAdapter({ sessionsDirectory: sessions, codexConversations: bindings })
  .buildResumeSpec({ id, provider: "codex", cwd, createdAt, sandbox: "read-only" } as SessionRecord).args.at(-1);

async function rollout(record: CodexConversationBinding, marker?: string) {
  await fs.writeFile(record.transcriptPath, line({ type: "session_meta", payload: {
    id: record.nativeSessionId, cwd, timestamp: createdAt, originator: "codex-tui",
  } }) + (marker ? line({ type: "turn_context", payload: { developer_instructions: codexSessionMarker(marker) } }) : "")
    + line({ type: "event_msg", payload: { type: "user_message", message: "first brief" } })
    + line({ type: "event_msg", timestamp: createdAt, payload: { type: "task_complete", turn_id: "one", last_agent_message: "done" } }));
}

// Hold both discoveries after selection, before either can publish its claim.
function pairDiscoveries(identity?: { id: string; text: string }) {
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  const claim = bindings.claim.bind(bindings);
  let arrived = 0;
  vi.spyOn(bindings, "claim").mockImplementation(async (...args) => {
    if (++arrived === 2) release();
    await gate;
    return claim(...args);
  });
  return [1, 2].map(() => new CodexConversationDiscovery(bindings).resolve(input(), identity, sessions));
}

beforeEach(async () => {
  root = await fs.mkdtemp(join(tmpdir(), "codex-claimants-"));
  sessions = join(root, "sessions");
  day = join(sessions, "2026", "10", "13");
  bindings = new CodexConversationBindingStore(root);
  transcripts = new ThreadTranscriptStore(root, { codexSessionsDirectory: sessions, codexConversations: bindings });
  await fs.mkdir(day, { recursive: true });
  await fs.mkdir(bindings.directory, { recursive: true });
  io.reads.length = io.sync.length = io.peak = 0;
});
afterEach(async () => {
  vi.restoreAllMocks();
  io.afterRead = io.afterStat = undefined;
  await fs.rm(root, { recursive: true, force: true });
});

describe("host Codex ownership index", () => {
  it("shares failed parent sync across identical discoveries and requires durable recovery", async () => {
    await rollout(binding(), A);
    const renames = vi.spyOn(fs, "rename");
    const { open } = fs;
    let failing = true, synced = 0;
    vi.spyOn(fs, "open").mockImplementation(async (...args) => {
      const handle = await open(...args);
      if (args[0] === bindings.directory) {
        const sync = handle.sync.bind(handle);
        vi.spyOn(handle, "sync").mockImplementation(async () => {
          if (failing) throw new Error("failed parent sync");
          await sync();
          synced++;
        });
      }
      return handle;
    });
    const results = await Promise.allSettled(pairDiscoveries());
    expect(results).toMatchObject(Array(2).fill({ status: "rejected", reason: { message: "failed parent sync" } }));
    expect(renames).toHaveBeenCalledTimes(1);
    expect(synced).toBe(0);
    expect(JSON.parse(await fs.readFile(pathFor(A), "utf8"))).toEqual(binding());
    expect(() => resume()).toThrow(CodexResumeError);
    expect(() => bindings.readSync(A)).toThrow("NATIVE_BINDING_BUSY");
    await expect(bindings.read(A)).rejects.toThrow("failed parent sync");
    const retry = () => new CodexConversationDiscovery(new CodexConversationBindingStore(root))
      .resolve(input(), undefined, sessions);
    await expect(retry()).rejects.toThrow("failed parent sync");
    failing = false;
    expect(await retry()).toMatchObject({ status: "available" });
    expect(synced).toBe(1);
    expect(resume()).toBe("native-a");
  });

  it("allows a durable replacement to supersede an uncertain rename", async () => {
    const { open } = fs;
    vi.spyOn(fs, "open").mockImplementation(async (...args) => {
      const handle = await open(...args);
      if (args[0] === bindings.directory) vi.spyOn(handle, "sync").mockRejectedValue(new Error("no sync"));
      return handle;
    });
    await expect(bindings.record(binding())).rejects.toThrow("no sync");
    expect(() => bindings.lookupSync(A)).toThrow("NATIVE_BINDING_BUSY");
    vi.restoreAllMocks();
    const replacement = binding(A, "native-b");
    await bindings.record(replacement);
    expect(bindings.lookupSync(A).binding).toEqual(replacement);
  });

  it.each(["sibling", "replacement"])("checks all owners after reading the bound resume header (%s)", async kind => {
    await external(binding());
    await external(binding(B, "native-b"));
    await rollout(binding(), A);
    expect(resume()).toBe("native-a");
    const { openSync } = syncFs;
    vi.spyOn(syncFs, "openSync").mockImplementation((...args) => {
      if (args[0] === binding().transcriptPath) {
        if (kind === "sibling") syncFs.writeFileSync(pathFor(B), line(binding(B)));
        else {
          syncFs.copyFileSync(pathFor(A), pathFor(A) + ".new");
          syncFs.renameSync(pathFor(A) + ".new", pathFor(A));
        }
      }
      return openSync(...args);
    });
    expect(() => resume()).toThrow(CodexResumeError);
    expect(bindings.claimantsSync("native-a")).toEqual(kind === "sibling" ? [A, B] : [A]);
  });

  it.each(["stem", "suffix"])("keeps malformed bytes under an alternate case %s", async kind => {
    const id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const alias = kind === "stem" ? pathFor(id.toUpperCase()) : join(bindings.directory, id + ".JSON");
    await rollout(binding(id), id);
    await fs.writeFile(alias, "{broken");
    if (!syncFs.existsSync(pathFor(id))) {
      // On a case-sensitive filesystem these are independent paths.
      expect((await bindings.lookup(id)).invalid).toBe(false);
      expect((await bindings.claim(binding(id), undefined)).binding).toEqual(binding(id));
    } else {
      expect.soft(() => resume(id)).toThrow(CodexResumeError);
      expect.soft(bindings.canClaimSync(id, "native-a")).toBe(false);
      expect.soft(await transcripts.observeProviderTurns(input(id))).toMatchObject({
        nativeSourceReason: "NATIVE_BINDING_INVALID", turns: [],
      });
      expect.soft((await bindings.claim(binding(id), undefined)).invalid).toBe(true);
    }
    expect(await fs.readFile(alias, "utf8")).toBe("{broken");
  });

  it("allows resume during unrelated removal but fences removal of the bound actor", async () => {
    await external(binding());
    await rollout(binding(), A);
    expect(resume()).toBe("native-a");
    const unrelated = bindings.remove(B);
    try { expect(resume()).toBe("native-a"); } finally { await unrelated; }
    expect(resume()).toBe("native-a");
    const own = bindings.remove(A);
    try { expect(() => resume()).toThrow(CodexResumeError); } finally { await own; }
  });

  it("shares one durable upgrade across identical legacy discoveries", async () => {
    await external(binding());
    await rollout(binding());
    const rename = vi.spyOn(fs, "rename");
    const results = await Promise.all(pairDiscoveries({ id: "launch", text: "first brief" }));
    expect(results.map(result => result.status)).toEqual(["available", "available"]);
    expect(results[0]!.binding).toBe(results[1]!.binding);
    expect(rename).toHaveBeenCalledTimes(1);
    expect(await bindings.claimants("native-a")).toEqual([A]);
    expect(bindings.readSync(A)?.launchIdentity?.id).toBe("launch");
  });

  it("only accepts a late upgrade against its own unchanged result", async () => {
    await external(binding());
    const previous = (await bindings.lookup(A)).binding!;
    const match = { ...binding(), launchIdentity: { id: "launch" } };
    const first = await bindings.claim(match, previous);
    expect(first.conflict).toBe(false);
    const other = new CodexConversationBindingStore(root);
    expect(await other.claim(match, previous)).toEqual(first);
    await fs.copyFile(pathFor(A), pathFor(A) + ".new");
    await fs.rename(pathFor(A) + ".new", pathFor(A));
    expect((await other.claim(match, previous)).conflict).toBe(true);
  });

  it("refuses a rollout changed between selection and conditional persistence", async () => {
    await rollout(binding(), A);
    const claim = bindings.claim.bind(bindings);
    vi.spyOn(bindings, "claim").mockImplementation(async (...args) => {
      await fs.appendFile(binding().transcriptPath, line({ type: "turn_context",
        payload: { developer_instructions: codexSessionMarker(B) } }));
      return claim(...args);
    });
    expect(await transcripts.observeProviderTurns(input())).toMatchObject({ nativeSourceStatus: "conflict", turns: [] });
    expect(await bindings.exists(A)).toBe(false);
  });

  it("does not retain absent retirement IDs without an intervening scan", async () => {
    await external(binding());
    expect(await bindings.claimants("native-a")).toEqual([A]);
    for (let i = 0; i < 1000; i++) await bindings.remove(randomUUID());
    const { index } = bindings as unknown as { index: { dirty: Set<string> } };
    expect(index.dirty.size).toBe(0);
  });

  it("shares one bounded cold scan and one metadata pass per six simultaneous requests", async () => {
    const records = Array.from({ length: 327 }, () => binding(randomUUID(), randomUUID()));
    for (const record of records) await external(record);
    await fs.writeFile(join(bindings.directory, "ignored.json"), "invalid");
    await fs.writeFile(pathFor(A) + ".pending", line(binding()));
    const lists = vi.spyOn(fs, "readdir"), stats = vi.spyOn(fs, "lstat");
    const readers = records.slice(0, 6).map(record => {
      const store = new CodexConversationBindingStore(root);
      return () => store.claimants(record.nativeSessionId);
    });
    const check = async () => expect(await Promise.all(readers.map(read => read())))
      .toEqual(records.slice(0, 6).map(record => [record.sessionId]));
    await check();
    expect(lists).toHaveBeenCalledTimes(1);
    expect(io.reads).toHaveLength(327);
    expect(new Set(io.reads).size).toBe(327);
    expect(io.peak).toBeLessThanOrEqual(8);
    io.reads.length = 0;
    stats.mockClear();
    await check();
    expect(stats).toHaveBeenCalledTimes(327);
    expect(io.reads).toEqual([]);
    const first = records[0]!;
    bindings.claimantsSync(first.nativeSessionId).pop();
    expect(await bindings.claimants(first.nativeSessionId)).toEqual([first.sessionId]);
    expect(io.sync).toEqual([]);
  });

  it("reads zero unchanged JSON files through actual bound observations and synchronous resumes", async () => {
    const records = Array.from({ length: 6 }, () => binding(randomUUID(), randomUUID()));
    for (const record of records) {
      await external(record);
      await rollout(record, record.sessionId);
    }
    const poll = async () => {
      const results = await Promise.all(records.map(record =>
        transcripts.observeProviderTurns({ ...input(record.sessionId), codexMarkerRequired: true })));
      expect(results.map(result => result.nativeSessionId)).toEqual(records.map(record => record.nativeSessionId));
      for (const result of results) expect(result.turns).toMatchObject([{ text: "done" }]);
    };
    await poll();
    expect(io.reads).toHaveLength(6);
    io.reads.length = 0;
    await poll();
    await poll();
    for (const record of records) expect(resume(record.sessionId)).toBe(record.nativeSessionId);
    expect(io.reads).toEqual([]);
    expect(io.sync).toEqual([]);
  });

  it("notices new, same-size rewritten, renamed, removed and corrupt files on the next poll", async () => {
    await external(binding());
    await rollout(binding());
    const poll = () => transcripts.observeProviderTurns({ ...input(), allowFallback: true });
    expect(await poll()).toMatchObject({ nativeSessionId: "native-a" });
    io.reads.length = 0;
    await external(binding(B, "native-b"));
    const fixed = new Date("2020-01-01T00:00:00Z");
    await fs.utimes(pathFor(B), fixed, fixed);
    expect(await poll()).toMatchObject({ nativeSessionId: "native-a" });
    expect(io.reads.splice(0)).toEqual([pathFor(B)]);
    const before = await fs.stat(pathFor(B), { bigint: true });
    await external(binding(B));
    await fs.utimes(pathFor(B), fixed, fixed);
    expect(await fs.stat(pathFor(B), { bigint: true })).toMatchObject({
      size: before.size, ino: before.ino, mtimeNs: before.mtimeNs,
    });
    expect(await poll()).toMatchObject({ nativeSourceReason: "NATIVE_BINDING_MULTIPLE_CLAIMANTS", turns: [] });
    expect(io.reads.splice(0)).toEqual([pathFor(B)]);
    expect(() => resume()).toThrow(CodexResumeError);
    await fs.writeFile(pathFor(B) + ".new", line(binding(B, "native-b")));
    await fs.rename(pathFor(B) + ".new", pathFor(B));
    expect(await poll()).toMatchObject({ nativeSessionId: "native-a" });
    expect(io.reads.splice(0)).toEqual([pathFor(B)]);
    await external(binding(B));
    expect(await poll()).toMatchObject({ nativeSourceStatus: "conflict" });
    await fs.unlink(pathFor(B));
    expect(await poll()).toMatchObject({ nativeSessionId: "native-a" });
    await fs.writeFile(pathFor(A), "{");
    expect(await poll()).toMatchObject({ nativeSourceReason: "NATIVE_BINDING_INVALID", nativeFallbackAllowed: false, turns: [] });
    await external(binding());
    expect(await poll()).toMatchObject({ nativeSessionId: "native-a" });
    await fs.rename(bindings.directory, bindings.directory + ".old");
    await fs.mkdir(bindings.directory);
    expect(await poll()).toMatchObject({ nativeSourceStatus: "unbound", turns: [] });
    expect(await bindings.claimants("native-a")).toEqual([]);
  });

  it.each(["wrong actor", "malformed", "extra key"])("refuses a %s record even with a matching rollout marker", async kind => {
    await rollout(binding(), A);
    await external(binding());
    expect(resume()).toBe("native-a");
    const bad = kind === "wrong actor" ? line(binding(B)) : kind === "malformed" ? "{" : line({ ...binding(), extra: true });
    await fs.writeFile(pathFor(A), bad);
    expect(() => resume()).toThrow(CodexResumeError);
    expect(await transcripts.observeProviderTurns(input())).toMatchObject({ nativeSourceReason: "NATIVE_BINDING_INVALID", turns: [] });
    expect(await bindings.claimants("native-a")).toEqual([]);
    expect(io.reads).toEqual([]);
  });

  it("rechecks sync ownership, including marker fallback, and shares its refreshed entries with capture", async () => {
    await rollout(binding(), A);
    await external(binding());
    expect(resume()).toBe("native-a");
    await external(binding(B));
    expect(() => resume()).toThrow(CodexResumeError);
    expect(io.sync).toEqual([pathFor(A), pathFor(B)]);
    expect(await bindings.claimants("native-a")).toEqual([A, B]);
    expect(io.reads).toEqual([]);
    await fs.unlink(pathFor(A));
    expect(() => resume()).toThrow(CodexResumeError);
    await fs.unlink(pathFor(B));
    expect(resume()).toBe("native-a");
    await external(binding());
    await rollout(binding(), B);
    expect(() => resume()).toThrow(CodexResumeError);
  });

  it.each(["add", "edit"])("rescans after a duplicate appears mid-read by %s", async change => {
    await external(binding());
    if (change === "edit") await external(binding(B, "native-b"));
    await bindings.claimants("native-a");
    await external({ ...binding(), launchIdentity: { id: "new" } });
    io.afterRead = async path => {
      if (path !== pathFor(A)) return;
      io.afterRead = undefined;
      await external(binding(B));
    };
    expect(await bindings.claimants("native-a")).toEqual([A, B]);
    expect((await bindings.lookup(A)).conflict).toBe(true);
  });

  it("refuses continuously changing files, without poisoning the next scan", async () => {
    await external(binding());
    io.afterRead = async () => {
      await fs.writeFile(pathFor(A) + ".new", line(binding()));
      await fs.rename(pathFor(A) + ".new", pathFor(A));
    };
    await expect(bindings.claimants("native-a")).rejects.toThrow("NATIVE_BINDING_UNSTABLE");
    io.afterRead = undefined;
    expect(await bindings.claimants("native-a")).toEqual([A]);
  });

  it("does not give a late caller an in-place sibling stamp from before its request", async () => {
    await external(binding());
    await external(binding(B, "native-b"));
    expect(await bindings.claimants("native-a")).toEqual([A]);
    let late: Promise<string[]> | undefined;
    io.afterStat = async path => {
      if (path !== pathFor(B)) return;
      io.afterStat = undefined;
      await external(binding(B));
      late = bindings.claimants("native-a");
    };
    await bindings.claimants("native-a");
    expect(await late).toEqual([A, B]);
  });

  it("never scans sibling bindings for an unbound session without a candidate", async () => {
    await external(binding(B));
    const lists = vi.spyOn(fs, "readdir");
    expect(await transcripts.observeProviderTurns(input())).toMatchObject({ nativeSourceStatus: "missing" });
    expect(() => resume()).toThrow(CodexResumeError);
    expect(lists.mock.calls.some(([path]) => path === bindings.directory)).toBe(false);
    expect(io.reads).toEqual([]);
    expect(io.sync).toEqual([]);
  });

  it("does not overwrite a newer exact record while upgrading launch evidence", async () => {
    await external(binding());
    const { binding: previous } = await bindings.lookup(A);
    const replacement = binding(A, "native-b");
    await external(replacement);
    const result = await bindings.claim({ ...binding(), launchIdentity: { id: "brief" } }, previous);
    expect(result.conflict).toBe(true);
    expect(bindings.readSync(A)).toEqual(replacement);
    expect(await bindings.claimants("native-a")).toEqual([]);
  });

  it("fences an overlapping local writer and shares the post-write result among waiters", async () => {
    await external(binding());
    const other = new CodexConversationBindingStore(root);
    let write: Promise<void> | undefined;
    io.afterRead = async () => {
      io.afterRead = undefined;
      write = other.record(binding(B));
      expect(() => bindings.claimantsSync("native-a")).toThrow("NATIVE_BINDING_BUSY");
      expect(() => resume()).toThrow(CodexResumeError);
    };
    expect(await Promise.all([bindings.claimants("native-a"), other.claimants("native-a")])).toEqual([[A, B], [A, B]]);
    await write;
    await other.remove(B);
    expect(bindings.claimantsSync("native-a")).toEqual([A]);
  });

  it("does not publish an older async scan over a newer synchronous generation", async () => {
    await external(binding());
    io.afterRead = async () => {
      io.afterRead = undefined;
      await external(binding(A, "native-b"));
      expect(bindings.claimantsSync("native-b")).toEqual([A]);
    };
    expect(await bindings.claimants("native-a")).toEqual([]);
    expect(await bindings.claimants("native-b")).toEqual([A]);
  });

  it("permits only one of two simultaneous legacy discoveries to persist the same rollout", async () => {
    await rollout(binding());
    const results = await Promise.all([A, B].map(sessionId =>
      new CodexConversationDiscovery(new CodexConversationBindingStore(root))
        .resolve(input(sessionId), { id: sessionId, text: "first brief" }, sessions)));
    expect(results.map(result => result.status).sort()).toEqual(["available", "conflict"]);
    const winner = results[0]!.status === "available" ? A : B;
    expect(await bindings.claimants("native-a")).toEqual([winner]);
    expect(await fs.readdir(bindings.directory)).toEqual([winner + ".json"]);
  });

  it("never relabels projected turns after a replacement with a new binding generation", async () => {
    await external(binding());
    await rollout(binding(), A);
    const scan = JsonlOffsetReader.prototype.scan;
    let scans = 0;
    vi.spyOn(JsonlOffsetReader.prototype, "scan").mockImplementation(async function(this: JsonlOffsetReader, path, visit) {
      await scan.call(this, path, visit);
      if (++scans === 2) await bindings.record(binding(A, "native-b"));
    });
    expect(await transcripts.observeProviderTurns(input())).toMatchObject({
      nativeSourceStatus: "conflict", nativeSourceAvailable: false, turns: [],
    });
    expect(await bindings.claimants("native-b")).toEqual([A]);
  });

  it.each(["file", "directory"])("rejects a failed %s fsync and revalidates the actual rename outcome", async phase => {
    await bindings.record(binding());
    expect(await bindings.claimants("native-a")).toEqual([A]);
    const open = fs.open;
    vi.spyOn(fs, "open").mockImplementation(async (...args) => {
      const handle = await open(...args);
      const target = String(args[0]);
      if (phase === "file" ? target.endsWith(".pending") : target === bindings.directory) {
        vi.spyOn(handle, "sync").mockRejectedValueOnce(new Error("injected fsync failure"));
      }
      return handle;
    });
    await expect(bindings.record(binding(A, "native-b"))).rejects.toThrow("injected fsync failure");
    const expected = phase === "file" ? "native-a" : "native-b";
    expect(await bindings.claimants(expected)).toEqual([A]);
    expect(await fs.readdir(bindings.directory)).toEqual([A + ".json"]);
    expect((await fs.stat(pathFor(A))).mode & 0o777).toBe(0o600);
    expect(JSON.parse(await fs.readFile(pathFor(A), "utf8"))).toEqual(binding(A, expected));
  });
});
