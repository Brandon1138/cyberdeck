import { randomUUID } from "node:crypto";
import * as syncFs from "node:fs";
import * as fs from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CodexConversationBindingStore } from "../../src/persistence/codex-conversation-bindings.js";
import { CodexConversationDiscovery } from "../../src/persistence/codex-conversation-discovery.js";
import { codexLaunchFingerprint } from "../../src/persistence/thread-transcript-lines.js";
import { ThreadTranscriptStore } from "../../src/persistence/thread-transcript-store.js";
import { codexSessionMarker } from "../../src/providers/codex/native-session-identity.js";

// Keep real filesystem behavior, with configurable exports for per-test I/O counters.
vi.mock("node:fs", async original => ({ ...await original<typeof import("node:fs")>() }));
vi.mock("node:fs/promises", async original => ({ ...await original<typeof import("node:fs/promises")>() }));

const createdAt = "2026-10-13T10:00:00.000Z";
const frame = (type: string, payload: unknown) => JSON.stringify({ type, payload, timestamp: createdAt }) + "\n";
const marker = (id: string) => frame("turn_context", { developer_instructions: codexSessionMarker(id) });

let root: string, sessions: string, bindings: CodexConversationBindingStore, store: ThreadTranscriptStore;
beforeEach(async () => {
  root = await fs.mkdtemp(join(tmpdir(), "codex-claimant-poll-"));
  sessions = join(root, "sessions");
  await fs.mkdir(sessions);
  bindings = new CodexConversationBindingStore(root);
  store = new ThreadTranscriptStore(root, { codexSessionsDirectory: sessions, codexConversations: bindings });
  await store.init();
});
afterEach(async () => {
  vi.restoreAllMocks();
  await fs.rm(root, { recursive: true, force: true });
});

async function actor(marked = true) {
  const sessionId = randomUUID(), nativeSessionId = randomUUID(), initialInstructionId = randomUUID();
  const transcriptPath = join(sessions, nativeSessionId + ".jsonl");
  const input = { sessionId, provider: "codex", cwd: root, createdAt, turnNumber: 1, allowFallback: true,
    codexMarkerRequired: marked, ...(marked ? { initialInstructionId } : {}) };
  const binding = { sessionId, cwd: root, nativeSessionId, transcriptPath, ...(marked ? {
    launchIdentity: { id: initialInstructionId, textHash: codexLaunchFingerprint("brief") },
  } : {}) };
  const rollout = (brief: string) =>
    frame("session_meta", { id: nativeSessionId, cwd: root, timestamp: createdAt, originator: "codex-tui" })
    + (marked ? marker(sessionId) : "") + frame("event_msg", { type: "user_message", message: brief })
    + frame("event_msg", { type: "task_complete", turn_id: "one", last_agent_message: "answer" });
  await fs.writeFile(transcriptPath, rollout("brief"));
  await bindings.record(binding);
  return { binding, input, rollout, transcriptPath, initialInstructionId };
}

describe("host Codex claimant polling", () => {
  it.each(["stat", "projection open"])("rejects foreign frames appended after warm rollout %s", async phase => {
    const { input, transcriptPath } = await actor();
    const seen: string[] = [];
    const reader = new ThreadTranscriptStore(root, { codexConversations: bindings, codexSessionsDirectory: sessions,
      continuity: { event: async () => {}, beforeDelete: async () => {},
        native: async (_id, _offset, message) => { seen.push(message.text); } } });
    const poll = () => reader.observeProviderTurns(input);
    expect(await poll()).toMatchObject({ turns: [{ text: "answer" }] });
    expect(seen).toContain("answer");
    seen.length = 0;
    let injected = false;
    const inject = async (path: unknown) => {
      if (injected || path !== transcriptPath) return;
      injected = true;
      await fs.appendFile(transcriptPath, marker(randomUUID())
        + frame("event_msg", { type: "task_complete", turn_id: "two", last_agent_message: "foreign" }));
    };
    const { stat, open } = fs;
    if (phase === "stat") {
      vi.spyOn(fs, "stat").mockImplementation(async (...args) => {
        const info = await stat(...args);
        await inject(args[0]);
        return info;
      });
    } else {
      vi.spyOn(fs, "open").mockImplementation(async (...args) => {
        const file = await open(...args);
        await inject(args[0]);
        return file;
      });
    }
    const result = await poll();
    expect(injected).toBe(true);
    expect.soft(seen).toEqual([]);
    expect(result).toMatchObject({ nativeSourceStatus: "conflict", turns: [], nativeFallbackAllowed: false });
    expect(await poll()).toMatchObject({ nativeSourceStatus: "conflict", turns: [] });
  });

  it.each(["metadata", "warm metadata", "projection"])("rejects an in-place sibling claim during %s", async phase => {
    const { input, binding, transcriptPath } = await actor();
    const sibling = (await actor()).binding;
    const siblingPath = join(bindings.directory, sibling.sessionId + ".json");
    if (phase !== "metadata") await bindings.claimants(binding.nativeSessionId);
    let injected = false;
    const inject = () => {
      if (injected) return;
      injected = true;
      syncFs.writeFileSync(siblingPath, JSON.stringify({ ...sibling, nativeSessionId: binding.nativeSessionId }) + "\n");
    };
    const { createReadStream } = syncFs;
    vi.spyOn(syncFs, "createReadStream").mockImplementation((...args) => {
      if (phase !== "projection" && args[0] === transcriptPath) inject();
      return createReadStream(...args);
    });
    const reader = new ThreadTranscriptStore(root, { codexConversations: bindings, codexSessionsDirectory: sessions,
      continuity: { event: async () => {}, beforeDelete: async () => {},
        native: async () => { if (phase === "projection") inject(); } } });
    const result = await reader.observeProviderTurns(input);
    expect(injected).toBe(true);
    expect(result).toMatchObject({ nativeSourceStatus: "conflict", turns: [], nativeFallbackAllowed: false });
    expect(await bindings.claimants(binding.nativeSessionId)).toHaveLength(2);
  });

  it("does not let a concurrent observation skip a failed continuity write", async () => {
    const { input } = await actor();
    let writing!: () => void, release!: () => void;
    const started = new Promise<void>(resolve => { writing = resolve; });
    const gate = new Promise<void>(resolve => { release = resolve; });
    let fail = true;
    const reader = new ThreadTranscriptStore(root, { codexConversations: bindings, codexSessionsDirectory: sessions,
      continuity: { event: async () => {}, beforeDelete: async () => {}, native: async () => {
        if (!fail) return;
        writing();
        await gate;
        throw new Error("CONTINUITY_SYNC_FAILED");
      } } });
    const poll = () => reader.observeProviderTurns(input);
    const first = poll();
    await started;
    const project = CodexConversationDiscovery.prototype.project;
    vi.spyOn(CodexConversationDiscovery.prototype, "project").mockImplementationOnce(function(
      this: CodexConversationDiscovery, ...args) {
      const second = project.call(this, ...args);
      release();
      return second;
    });
    const results = await Promise.all([first, poll()]);
    for (const result of results) expect(result).toMatchObject({ nativeSourceReason: "CONTINUITY_SYNC_FAILED", turns: [] });
    fail = false;
    expect(await poll()).toMatchObject({ turns: [{ text: "answer" }] });
  });

  it("publishes validated continuity batches in order and resumes at the next complete frame", async () => {
    const { input, transcriptPath } = await actor();
    const seen: string[] = [];
    const reader = new ThreadTranscriptStore(root, { codexConversations: bindings, codexSessionsDirectory: sessions,
      continuity: { event: async () => {}, beforeDelete: async () => {},
        native: async (_id, _offset, message) => { seen.push(message.text.slice(0, 8)); } } });
    const poll = () => reader.observeProviderTurns(input);
    const large = frame("event_msg", { type: "user_message", message: "x".repeat(1024 * 1024) });
    const final = frame("event_msg", { type: "task_complete", turn_id: "two", last_agent_message: "second" });
    await fs.appendFile(transcriptPath, large + final.slice(0, -1));
    expect(await poll()).toMatchObject({ turns: [{ text: "answer" }] });
    expect(seen).toEqual(["brief", "answer", "xxxxxxxx"]);
    await fs.appendFile(transcriptPath, "\n");
    expect(await poll()).toMatchObject({ turns: [{ text: "answer" }, { text: "second" }] });
    await poll();
    expect(seen).toEqual(["brief", "answer", "xxxxxxxx", "second"]);
  });

  it("shares the cold scan and skips unchanged launch headers, first briefs and binding reads", async () => {
    const actors = await Promise.all(Array.from({ length: 6 }, () => actor()));
    const reads = vi.spyOn(fs, "readFile"), listings = vi.spyOn(fs, "readdir");
    const headers = vi.spyOn(syncFs, "createReadStream");
    const bindingReads = () => reads.mock.calls.filter(([path]) => String(path).startsWith(bindings.directory + "/"));
    const poll = async () => {
      const observations = await Promise.all(actors.map(({ input }) => store.observeProviderTurns(input)));
      expect(observations.map(value => value.nativeSessionId)).toEqual(actors.map(({ binding }) => binding.nativeSessionId));
      for (const observation of observations) expect(observation.turns).toMatchObject([{ text: "answer" }]);
    };
    await poll();
    expect(listings.mock.calls.filter(([path]) => path === bindings.directory)).toHaveLength(1);
    expect(bindingReads()).toHaveLength(6);
    expect(headers.mock.calls.length).toBeGreaterThan(0);
    headers.mockClear();
    reads.mockClear();
    await poll();
    await poll();
    expect(bindingReads()).toEqual([]);
    expect(headers).not.toHaveBeenCalled();
  });

  it("clears invalidation after removing a session that already has no binding", async () => {
    const { input } = await actor();
    await store.observeProviderTurns(input);
    await store.dropCodexBinding(randomUUID());
    await store.observeProviderTurns(input);
    const listings = vi.spyOn(fs, "readdir");
    expect(await store.observeProviderTurns(input)).toMatchObject({ nativeSourceAvailable: true });
    expect(listings.mock.calls.filter(([path]) => path === bindings.directory)).toEqual([]);
  });

  it("never carries a markerless success into a request that requires an actor marker", async () => {
    const { input } = await actor(false);
    expect(await store.observeProviderTurns(input)).toMatchObject({ nativeSourceAvailable: true });
    expect(await store.observeProviderTurns({ ...input, codexMarkerRequired: true })).toMatchObject({
      nativeSourceStatus: "unbound", nativeFallbackAllowed: false, turns: [],
    });
  });

  it("checks changed launch text even for an unchanged rollout, binding and instruction ID", async () => {
    const { input, initialInstructionId: id } = await actor();
    const discovery = new CodexConversationDiscovery(bindings);
    expect(await discovery.resolve(input, { id, text: "brief" }, sessions)).toMatchObject({ status: "available" });
    expect(await discovery.resolve(input, { id, text: "other" }, sessions)).toMatchObject({
      status: "unbound", reason: "NATIVE_LAUNCH_IDENTITY_UNAVAILABLE",
    });
  });

  it("rechecks a same-size brief rewrite and notices an appended foreign actor", async () => {
    const { input, transcriptPath, rollout } = await actor();
    const poll = () => store.observeProviderTurns(input);
    expect(await poll()).toMatchObject({ nativeSourceAvailable: true });
    await fs.writeFile(transcriptPath, rollout("other"));
    expect(await poll()).toMatchObject({ nativeSourceReason: "NATIVE_LAUNCH_IDENTITY_UNAVAILABLE", turns: [] });
    await fs.writeFile(transcriptPath, rollout("brief"));
    expect(await poll()).toMatchObject({ nativeSourceAvailable: true });
    await fs.appendFile(transcriptPath, marker(randomUUID()));
    expect(await poll()).toMatchObject({ nativeSourceStatus: "conflict", turns: [] });
  });

  it("refuses even a byte-identical binding replacement during projection", async () => {
    const { input } = await actor();
    const path = join(bindings.directory, input.sessionId + ".json");
    let replaced = false;
    const reader = new ThreadTranscriptStore(root, { codexConversations: bindings, codexSessionsDirectory: sessions,
      continuity: {
        event: async () => {}, beforeDelete: async () => {},
        native: async () => {
          if (replaced) return;
          replaced = true;
          await fs.copyFile(path, path + ".tmp");
          await fs.rename(path + ".tmp", path);
        },
      } });
    expect(await reader.observeProviderTurns(input)).toMatchObject({
      nativeSourceStatus: "conflict", nativeSourceAvailable: false, nativeFallbackAllowed: false, turns: [],
    });
    expect(replaced).toBe(true);
    expect(await reader.observeProviderTurns(input)).toMatchObject({ nativeSourceAvailable: true });
  });

  it("acknowledges replacement after the private file sync, rename and parent sync in order", async () => {
    const { binding } = await actor();
    const steps: string[] = [];
    const { open, rename } = fs;
    vi.spyOn(fs, "open").mockImplementation(async (...args) => {
      const file = await open(...args);
      const sync = file.sync.bind(file);
      vi.spyOn(file, "sync").mockImplementation(async () => {
        await sync();
        steps.push(args[0] === bindings.directory ? "sync directory" : "sync temp");
      });
      return file;
    });
    vi.spyOn(fs, "rename").mockImplementation(async (...args) => {
      await rename(...args);
      steps.push("rename");
    });
    await bindings.record({ ...binding, nativeSessionId: randomUUID() });
    steps.push("ack");
    expect(steps).toEqual(["sync temp", "rename", "sync directory", "ack"]);
  });
});
