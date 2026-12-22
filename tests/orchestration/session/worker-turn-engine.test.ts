import { codexLaunchFixture } from "../../fixtures/codex-launch.js";
import { afterEach, describe, expect, it, vi } from "vitest";
import { appendFile, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ThreadTranscriptStore } from "../../../src/persistence/thread-transcript-store.js";
import type { SessionRecord } from "../../../src/domain/session.js";
import { DELIVERY_HOLD_DETAIL } from "../../../src/domain/worker-truth.js";
import { WakeHeldError } from "../../../src/domain/instruction.js";
import { conversationPreview } from "../../../src/domain/conversation-preview.js";
import type {
  ReplayObservation,
  WorkerTurnEngineEffects,
  WorkerTurnObservationPort,
  WorkerTurnPreviewPort,
  WorkerTurnTranscript,
  WorkerTurnLedger,
  WorkerTurnTranscriptPort,
} from "../../../src/orchestration/session/worker-turn-ports.js";
import {
  WorkerTurnEngine,
  WorkerTurnEngineFactory,
} from "../../../src/orchestration/session/worker-turn-engine.js";

function sessionRecord(): SessionRecord {
  return {
    id: "11111111-1111-4111-8111-111111111111",
    provider: "codex",
    cwd: "/tmp/repo",
    detached: true,
    sandbox: "workspace-write",
    createdAt: "2026-08-20T09:00:00.000Z",
    updatedAt: "2026-08-20T09:00:00.000Z",
    executionState: "active",
    attachmentState: "detached",
    pid: 4242,
    exitCode: null,
    childIds: [],
    attentionState: "working",
  };
}

function harness(
  recordOverrides: Partial<SessionRecord> = {},
  options: { preview?: WorkerTurnPreviewPort; transcripts?: WorkerTurnTranscriptPort; tokenCount?: number; progressVersion?: () => number; workCycle?: ReplayObservation["workCycle"] } = {},
) {
  let frame = "";
  let activity: ReturnType<WorkerTurnObservationPort["activity"]> = "unknown";
  let composer: ReturnType<WorkerTurnObservationPort["composer"]> = {
    modalOpen: false,
    occupied: false,
    // These scenarios exercise an already recognized input surface. Startup uses real terminal
    // observations in provider-startup-readiness.test.ts.
    inputReady: true,
  };
  const replay: ReplayObservation = {
    appendBytes: (chunk) => { frame += chunk.toString("utf8"); },
    reset: (next) => { frame = next; },
    frameText: () => frame,
    strippedTail: (maxChars) => ({
      text: frame.slice(-maxChars),
      truncated: frame.length > maxChars,
    }),
    tokenCount: () => options.tokenCount,
    get version() { return frame.length; },
    ...(options.workCycle === undefined ? {} : { workCycle: options.workCycle }),
    ...(options.progressVersion === undefined ? {} : { progressVersion: options.progressVersion }),
  };
  const fatalTermination = vi.fn<WorkerTurnObservationPort["fatalTermination"]>()
    .mockReturnValue(undefined);
  const observations: WorkerTurnObservationPort = {
    createReplay: () => replay,
    activity: () => activity,
    composer: () => composer,
    fatalTermination,
    compactFrame: (text) => text,
    compactTerminal: (text) => text,
    fallbackTerminal: (text) => text,
    truncateResult: (text, maxChars) => text.slice(-maxChars),
  };
  const providerTurnObservation = vi.fn<
    (input: Parameters<NonNullable<WorkerTurnTranscriptPort["observeProviderTurns"]>>[0]) =>
    Promise<WorkerTurnTranscript[]>
  >()
    .mockResolvedValue([]);
  const observeProviderTurns = vi.fn<
    NonNullable<WorkerTurnTranscriptPort["observeProviderTurns"]>
  >().mockImplementation(async (input) => ({
    sessionId: input.sessionId,
    provider: input.provider,
    turnNumber: input.turnNumber,
    turns: (await providerTurnObservation(input)).map((turn, index) => ({
      providerTurnId: `test:${input.turnNumber + index}`,
      providerOccurredAt: "2026-08-20T09:00:00.000Z",
      text: turn.text ?? "",
      transport: turn.data?.transport === "provider-native"
        ? "provider-native"
        : "terminal-replay-fallback",
    })),
  }));
  const commitProviderTurns = vi.fn<
    NonNullable<WorkerTurnTranscriptPort["commitProviderTurns"]>
  >().mockImplementation(async (observation) => observation.turns.map((turn) => ({
    text: turn.text,
    data: { ...(turn.data ?? {}), transport: turn.transport },
  })));
  const readTranscriptMessages = vi.fn<
    NonNullable<WorkerTurnTranscriptPort["readTranscriptMessages"]>
  >().mockResolvedValue([]);
  const readObservedModel = vi.fn<
    NonNullable<WorkerTurnTranscriptPort["readObservedModel"]>
  >().mockResolvedValue(undefined);
  const transcripts: WorkerTurnTranscriptPort = {
    append: vi.fn(async () => undefined),
    observeProviderTurns,
    commitProviderTurns,
    readTranscriptMessages,
    readObservedModel,
  };
  const writes: Buffer[] = [];
  const effects: WorkerTurnEngineEffects = {
    snapshot: () => frame,
    write: (data) => { writes.push(Buffer.from(data)); },
    appendEvent: vi.fn(async () => undefined),
    persist: vi.fn(async () => undefined),
    setAttention: vi.fn(async () => undefined),
    notifyInstructionState: vi.fn(),
    notifyDeliveryBoundary: vi.fn(),
    notifySessionUpdate: vi.fn(),
  };
  const record: SessionRecord = { ...sessionRecord(), ...recordOverrides };
  const engine = new WorkerTurnEngineFactory({
    observations,
    transcripts: options.transcripts ?? transcripts,
    effects,
    workerStallSeconds: 120,
    ...(options.preview === undefined ? {} : { preview: options.preview }),
  }).create(record, 128 * 1024);
  engines.push(engine);
  return {
    engine,
    observations: {
      set activity(next: typeof activity) { activity = next; },
      set composer(next: typeof composer) { composer = next; },
    },
    // Existing scenarios control the side-effect-free observation payload through this mock.
    captureProviderTurns: providerTurnObservation,
    commitProviderTurns,
    effects,
    fatalTermination,
    readObservedModel,
    readTranscriptMessages,
    observeProviderTurns,
    record,
    replay: () => frame,
    writes,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, reject, resolve };
}

async function flushMicrotasks(): Promise<void> {
  for (let turn = 0; turn < 12; turn += 1) await Promise.resolve();
}

const engines: WorkerTurnEngine[] = [];
const roots: string[] = [];

afterEach(async () => {
  while (engines.length > 0) engines.pop()?.releaseTimers();
  vi.useRealTimers();
  for (const root of roots.splice(0)) await rm(root, { recursive: true, force: true });
});

describe("Claude transcript Stop settlement without screen bytes", () => {
  const frame = (id: string, second: number, text = id) => ({
    type: "assistant", timestamp: `2026-08-20T09:00:0${second}.000Z`,
    message: { id, role: "assistant", stop_reason: "end_turn", content: [{ type: "text", text }] },
  });
  const stop = (id: string, second: number) => ({
    type: "system", subtype: "turn_duration", uuid: id,
    timestamp: `2026-08-20T09:00:0${second}.100Z`, durationMs: 100,
  });
  const lines = (...frames: unknown[]) => frames.map((value) => JSON.stringify(value)).join("\n") + "\n";
  async function nativeHarness() {
    vi.useFakeTimers();
    const root = await mkdtemp(join(tmpdir(), "claude-stop-"));
    roots.push(root);
    const projects = join(root, "projects");
    const directory = join(projects, "-tmp-repo");
    await mkdir(directory, { recursive: true });
    const store = new ThreadTranscriptStore(root, { claudeProjectsDirectory: projects });
    const current = harness({ provider: "claude", kind: "worker" }, { transcripts: store, tokenCount: 10 });
    current.engine.finishInitialization(true);
    // Native completion must settle truth even when no input surface has ever been drawn.
    current.observations.composer = { occupied: false, modalOpen: false, inputReady: false };
    const path = join(directory, `${current.record.id}.jsonl`);
    await store.append({ sessionId: current.record.id, kind: "prompt", source: "human", text: "launch", data: { initial: true } });
    const poll = vi.spyOn(current.engine, "reconcileCanonicalTurns");
    async function tick() {
      await vi.advanceTimersByTimeAsync(1_500);
      await poll.mock.results.at(-1)?.value;
    }
    return { ...current, root, projects, store, path, tick, poll };
  }

  it("settles one launch prompt on turn_duration and publishes the notification producer's session update", async () => {
    const f = await nativeHarness();
    await writeFile(f.path, lines(frame("first", 1)));
    await f.tick();
    expect(f.engine.completedTurns).toBe(0);
    expect(f.engine.projectTruth().state).toBe("working");
    vi.mocked(f.effects.notifySessionUpdate).mockClear();
    const notifications: ReturnType<WorkerTurnEngine["projectTruth"]>[] = [];
    vi.mocked(f.effects.notifySessionUpdate).mockImplementation(() => {
      notifications.push(f.engine.projectTruth());
    });
    await appendFile(f.path, lines(stop("stop-first", 1)));
    await f.tick();
    expect(f.engine.waitResult(1)).toMatchObject({ status: "completed", completedTurns: 1, provenance: "provider-transcript" });
    expect(f.engine.projectTruth()).toMatchObject({ state: "idle", completedTurns: 1, canonicalTurns: 1 });
    expect(notifications.at(-1)).toMatchObject({ state: "idle", completedTurns: 1, canonicalTurns: 1 });
    expect(f.effects.setAttention).toHaveBeenCalledWith("done", true);
    expect(f.replay()).toBe("");
    expect(f.writes).toEqual([]);
  });

  it("ignores duplicate Stop markers and already committed semanticTurnIds", async () => {
    const f = await nativeHarness();
    const notifications: ReturnType<WorkerTurnEngine["projectTruth"]>[] = [];
    vi.mocked(f.effects.notifySessionUpdate).mockImplementation(() => {
      notifications.push(f.engine.projectTruth());
    });
    const completed = lines(frame("first", 1), stop("stop-first", 1));
    await writeFile(f.path, completed);
    await f.tick();
    await appendFile(f.path, completed);
    await f.tick();
    await f.tick();
    // Reader invalidation/replay still defers to durable semanticTurnIds.
    await writeFile(f.path, completed);
    await f.tick();
    expect(f.engine.completedTurns).toBe(1);
    expect(f.engine.canonicalTurns).toBe(1);
    expect((await f.store.read(f.record.id)).events.filter((event) => event.kind === "turn")).toHaveLength(1);
    expect(notifications.at(-1)).toMatchObject({ state: "idle", completedTurns: 1, canonicalTurns: 1 });
  });

  it("holds an early Stop marker until preceding text arrives without skipping ordinals", async () => {
    const f = await nativeHarness();
    await writeFile(f.path, lines(stop("stop-first", 1), frame("second", 2), stop("stop-second", 2)));
    await f.tick();
    expect(f.engine.completedTurns).toBe(0);
    await appendFile(f.path, lines(frame("first", 1)));
    await f.tick();
    expect(f.engine.completedTurns).toBe(2);
    expect(f.engine.canonicalTurns).toBe(2);
    expect((await f.store.read(f.record.id)).events.filter((event) => event.kind === "turn")
      .map((event) => [event.data.turnNumber, event.text])).toEqual([[1, "first"], [2, "second"]]);
  });

  it("restores canonical counts on restart replay and assigns the next unseen turn ordinal", async () => {
    const f = await nativeHarness();
    await writeFile(f.path, lines(frame("first", 1), stop("stop-first", 1)));
    await f.tick();
    f.engine.releaseTimers();
    const store = new ThreadTranscriptStore(f.root, { claudeProjectsDirectory: f.projects });
    const restarted = harness({ provider: "claude", kind: "worker" }, { transcripts: store });
    const poll = vi.spyOn(restarted.engine, "reconcileCanonicalTurns");
    await vi.advanceTimersByTimeAsync(1_500);
    await poll.mock.results.at(-1)?.value;
    expect(restarted.engine.completedTurns).toBe(1);
    expect(restarted.engine.canonicalTurns).toBe(1);
    await appendFile(f.path, lines(frame("first", 1), stop("stop-first", 1), frame("second", 2), stop("stop-second", 2)));
    await vi.advanceTimersByTimeAsync(1_500);
    await poll.mock.results.at(-1)?.value;
    expect(restarted.engine.completedTurns).toBe(2);
    expect(restarted.engine.canonicalTurns).toBe(2);
    expect((await store.read(f.record.id)).events.filter((event) => event.kind === "turn")
      .map((event) => event.data.turnNumber)).toEqual([1, 2]);
  });

  it("restores the Claude ledger before an instruction submitted ahead of restart reconciliation assigns its ordinal", async () => {
    const f = await nativeHarness();
    await writeFile(f.path, lines(frame("first", 1), stop("stop-first", 1), frame("second", 2), stop("stop-second", 2)));
    await f.tick();
    expect(f.engine.completedTurns).toBe(2);
    f.engine.releaseTimers();

    // Historical Stop receipts end at 09:00:02.100; this input precedes the third turn at 03.000.
    const renderedAt = "2026-08-20T09:00:02.500Z";
    vi.setSystemTime(new Date(renderedAt));
    const store = new ThreadTranscriptStore(f.root, { claudeProjectsDirectory: f.projects });
    const restarted = harness({ provider: "claude", kind: "worker" }, { transcripts: store });
    const reconcile = vi.spyOn(restarted.engine, "reconcileCanonicalTurns");
    const delivery = await restarted.engine.submitInstruction({
      message: "third turn", encoded: Buffer.from("third turn\n"),
      source: "orchestrator", instructionId: "third-instruction",
    });
    expect(reconcile).toHaveBeenCalledOnce(); // Native preflight runs before the new ordinal is reserved.
    expect(delivery).toMatchObject({ state: "rendered", expectedTurn: 3, at: renderedAt });
    expect(restarted.engine.completedTurns).toBe(2);
    expect(restarted.engine.canonicalTurns).toBe(2);
    expect(restarted.engine.waitResult(delivery.expectedTurn!).status).not.toBe("completed");

    // Replaying historical receipts must not complete the newly rendered instruction.
    await restarted.engine.reconcileCanonicalTurns();
    expect(restarted.engine.waitResult(delivery.expectedTurn!).status).not.toBe("completed");
    expect(restarted.effects.notifyInstructionState).not.toHaveBeenCalledWith(
      expect.objectContaining({ instructionId: "third-instruction", state: "completed" }),
    );

    vi.setSystemTime(new Date("2026-08-20T09:00:03.100Z"));
    await appendFile(f.path, lines(frame("third", 3), stop("stop-third", 3)));
    await restarted.engine.reconcileCanonicalTurns();
    expect(restarted.engine.waitResult(delivery.expectedTurn!)).toMatchObject({
      status: "completed", completedTurns: 3, text: "third", provenance: "provider-transcript",
    });
    expect(restarted.effects.notifyInstructionState).toHaveBeenCalledWith(
      expect.objectContaining({ instructionId: "third-instruction", state: "completed", turn: 3 }),
    );
  });

  it.each([
    ["tool-only", { stop_reason: "tool_use", content: [{ type: "tool_use", id: "tool", name: "Read", input: {} }] }, "stop-textless"],
    ["empty", { stop_reason: "end_turn", content: [{ type: "text", text: "  " }] }, undefined],
  ] as const)("settles a %s Claude turn and the following text turn in order", async (_kind, message, stopId) => {
    const f = await nativeHarness();
    const textlessStop = { ...stop("stop-textless", 1), uuid: stopId };
    await writeFile(f.path, lines({
      type: "assistant", timestamp: "2026-08-20T09:00:01.000Z",
      message: { id: "textless", role: "assistant", ...message },
    }, textlessStop, frame("second", 2), stop("stop-second", 2)));
    await f.tick();
    expect(f.engine.waitResult(1)).toMatchObject({ status: "completed", text: "", provenance: "provider-transcript" });
    expect(f.engine.waitResult(2)).toMatchObject({ status: "completed", text: "second", completedTurns: 2 });
    expect(f.engine.canonicalTurns).toBe(2);
    const turns = (await f.store.read(f.record.id)).events.filter((event) => event.kind === "turn");
    expect(turns.map((event) => [event.data.turnNumber, event.text, event.data.semanticTurnId]))
      .toEqual([[1, "", `claude:stop:${stopId ?? textlessStop.timestamp}`], [2, "second", "claude:second"]]);

    f.engine.releaseTimers();
    const reopened = new ThreadTranscriptStore(f.root, { claudeProjectsDirectory: f.projects });
    const restarted = harness({ provider: "claude", kind: "worker" }, { transcripts: reopened });
    await restarted.engine.reconcileCanonicalTurns();
    expect(restarted.engine.waitResult(2)).toMatchObject({ status: "completed", text: "second", completedTurns: 2 });
    expect(restarted.engine.canonicalTurns).toBe(2);
    expect((await reopened.read(f.record.id)).events.filter((event) => event.kind === "turn")).toEqual(turns);
  });

  it("ignores sidechain stops and waits for a complete duration line", async () => {
    const f = await nativeHarness();
    const duration = JSON.stringify(stop("stop-first", 1));
    await writeFile(f.path, lines(frame("first", 1), { ...stop("subagent", 1), isSidechain: true }) + duration);
    await f.tick();
    expect(f.engine.completedTurns).toBe(0);
    await appendFile(f.path, "\n");
    await f.tick();
    expect(f.engine.completedTurns).toBe(1);
  });

  it("releases transcript polling at lifecycle fences", async () => {
    const f = await nativeHarness();
    f.engine.releaseTimers();
    await writeFile(f.path, lines(frame("first", 1), stop("stop-first", 1)));
    await vi.advanceTimersByTimeAsync(3_000);
    expect(f.poll).not.toHaveBeenCalled();
    expect(f.engine.completedTurns).toBe(0);
  });

  it("uses transcript movement to reset the stall clock without token or screen movement", async () => {
    const f = await nativeHarness();
    await writeFile(f.path, lines(frame("first", 1)));
    await f.tick();
    vi.setSystemTime(Date.now() + 120_000);
    expect(f.engine.waitResult(1).status).toBe("stalled");
    await appendFile(f.path, lines({ type: "system", subtype: "stop_hook_summary" }));
    await f.tick();
    expect(f.engine.waitResult(1).status).toBe("working");
    expect(f.engine.completedTurns).toBe(0);
    expect(f.replay()).toBe("");
  });

  it("waits through a Stop-hook continuation and records only the final assistant text", async () => {
    const f = await nativeHarness();
    await writeFile(f.path, lines(frame("continued", 1), { type: "system", subtype: "stop_hook_summary" }));
    await f.tick();
    expect(f.engine.completedTurns).toBe(0);
    await appendFile(f.path, lines(frame("final", 2), stop("stop-final", 2)));
    await f.tick();
    expect(f.engine.waitResult(1)).toMatchObject({ text: "final", provenance: "provider-transcript" });
    expect(f.engine.canonicalTurns).toBe(1);
  });
});

describe("WorkerTurnEngine", () => {
  it("keeps an input-ready idle session idle even after a long quiet interval", () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    const f = harness({}, { tokenCount: 42 });
    f.observations.activity = "awaiting-input";
    f.engine.finishInitialization(false);
    expect(f.engine.projectTruth().state).toBe("idle");
    vi.setSystemTime(300_000);
    expect(f.engine.projectTruth().state).toBe("idle");
    expect(f.engine.waitResult(1).status).toBe("waiting");
  });

  it("counts real screen progress alongside a quiet native transcript, but not raw repaints", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-08-20T09:00:00.000Z"));
    let screenProgress = 1;
    const f = harness({}, { progressVersion: () => screenProgress });
    f.observations.activity = "awaiting-input";
    f.engine.finishInitialization(false);
    f.observeProviderTurns.mockImplementation(async input => ({ ...input, turns: [],
      nativeSourceAvailable: true, nativeActivity: "working", activityVersion: "unchanged-source",
      nativeActivityEvidence: { id: "start", kind: "task_started", occurredAt: "2026-08-20T09:00:00.000Z" } }));
    f.observations.activity = "working";
    f.engine.appendOutput(Buffer.from("Working (0s • esc to interrupt)"));
    await f.engine.reconcileCanonicalTurns();
    vi.setSystemTime(Date.now() + 125_000);
    expect(f.engine.projectTruth().state).toBe("stalled");
    screenProgress++;
    f.engine.appendOutput(Buffer.from("Edited src/app.ts"));
    expect(f.engine.projectTruth().state).toBe("working");
    expect(f.engine.waitResult(1).status).toBe("working");
    vi.setSystemTime(Date.now() + 125_000);
    f.engine.appendOutput(Buffer.from("Working (4m 10s • esc to interrupt)"));
    expect(f.engine.projectTruth().state).toBe("stalled");
    expect(f.engine.completedTurns).toBe(0);
  });

  it("polls Codex during its first instructed turn despite continuous terminal redraws", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-08-20T09:00:00.000Z"));
    const f = harness({ initialInstructionId: "first-instruction" });
    f.observations.activity = "awaiting-input";
    f.engine.finishInitialization(false);
    f.observeProviderTurns.mockImplementation(async input => ({ ...input, turns: [],
      nativeSourceAvailable: true, nativeActivity: "working", activityVersion: `source:${Date.now()}`,
      nativeActivityEvidence: { id: "start", kind: "task_started", occurredAt: "2026-08-20T09:00:00.000Z" } }));
    f.observations.activity = "working";
    for (let i = 0; i < 10; i++) {
      f.engine.appendOutput(Buffer.from("spinner"));
      await vi.advanceTimersByTimeAsync(500);
    }
    expect(f.observeProviderTurns).toHaveBeenCalled();
    expect(f.engine.projectTruth().state).toBe("working");
    expect(f.engine.canonicalTurns).toBe(0);
  });

  it("identifies silence at the configured elapsed boundary and clears it on new progress", () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    let progress = 1;
    const f = harness({}, { progressVersion: () => progress });
    f.observations.activity = "awaiting-input";
    f.engine.finishInitialization(false);
    f.observations.activity = "working";
    f.engine.appendOutput(Buffer.from("Working"));
    vi.setSystemTime(119_999);
    expect(f.engine.projectTruth().state).toBe("working");
    for (const seconds of [120, 121, 3600]) {
      vi.setSystemTime(seconds * 1000);
      expect(f.engine.projectTruth()).toMatchObject({
        state: "stalled", stallKind: "no-progress", stalledForSeconds: seconds,
        terminal: false, completedTurns: 0,
      });
    }
    progress++;
    f.engine.appendOutput(Buffer.from("another file processed"));
    expect(f.engine.projectTruth().state).toBe("working");
    expect(f.engine.projectTruth().stallKind).toBeUndefined();
  });

  it("reports no observed progress for a known busy turn, including without a token counter", () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    const f = harness();
    f.observations.activity = "awaiting-input";
    f.engine.finishInitialization(false);
    f.observations.activity = "working";
    f.engine.appendOutput(Buffer.from("provider turn started"));
    vi.setSystemTime(125_000);
    expect(f.engine.waitResult(1)).toMatchObject({
      status: "stalled", truth: { state: "stalled" },
      stallReason: "no-observed-progress-while-turn-in-flight",
    });
  });

  it("uses the same terminal fault verdict for wait results and current truth", () => {
    const f = harness();
    f.fatalTermination.mockReturnValue({ kind: "provider-fault", reason: "Authentication failed",
      detail: "API Error: 401 authentication_error", at: "2026-10-13T12:00:00.000Z" });
    f.engine.appendOutput(Buffer.from("API Error: 401 authentication_error"));
    f.record.executionState = "errored";
    expect(f.engine.waitResult(1)).toMatchObject({
      status: "failed", truth: { state: "errored", terminal: true },
    });
  });

  it("reports an occupied unsent composer as an intervention rather than completed or running", async () => {
    const f = harness();
    await f.engine.submitInstruction({ message: "do work", encoded: Buffer.from("do work\r"), source: "orchestrator" });
    f.observations.composer = { modalOpen: false, occupied: true, inputReady: false, content: "do work" };
    expect(f.engine.waitResult(1)).toMatchObject({ status: "needs-input", truth: { state: "blocked-composer" } });
    expect(f.effects.setAttention).not.toHaveBeenCalledWith("working", true);
  });

  it.each(["composer-occupied", "worker-terminal", "lifecycle-fence"] as const)(
    "rechecks %s before writing an instruction after ledger restoration",
    async (boundary) => {
      const ledger = deferred<WorkerTurnLedger>();
      const transcripts: WorkerTurnTranscriptPort = {
        append: vi.fn(async () => undefined),
        readCompletionLedger: vi.fn(() => ledger.promise),
      };
      const f = harness({ provider: "claude" }, { transcripts });
      const submission = f.engine.submitInstruction({
        message: "new turn", encoded: Buffer.from("new turn\n"), source: "orchestrator", instructionId: "new",
      });
      expect(f.writes).toEqual([]);
      if (boundary === "composer-occupied") f.observations.composer = { occupied: true, modalOpen: false };
      if (boundary === "worker-terminal") f.record.executionState = "exited";
      if (boundary === "lifecycle-fence") f.engine.releaseTimers();
      ledger.resolve({ completedTurns: 2, canonicalTurns: 2, turns: [] });
      await expect(submission).resolves.toMatchObject(boundary === "worker-terminal"
        ? { state: "undelivered", hold: "worker-terminal" }
        : { state: "queued", hold: boundary === "composer-occupied" ? "composer-occupied" : "completion-restore-pending" });
      expect(f.writes).toEqual([]);
      if (boundary === "lifecycle-fence") expect(f.engine.completedTurns).toBe(0);
    },
  );

  it("waits for capture-owned Claude ledger restoration before submitting a new instruction", async () => {
    const ledger = deferred<WorkerTurnLedger>();
    const transcripts: WorkerTurnTranscriptPort = {
      append: vi.fn(async () => undefined),
      readCompletionLedger: vi.fn(() => ledger.promise),
      observeProviderTurns: vi.fn(async (input) => ({ ...input, turns: [] })),
      commitProviderTurns: vi.fn(async () => []),
    };
    const f = harness({ provider: "claude" }, { transcripts });
    const reconciliation = f.engine.reconcileCanonicalTurns();
    const submission = f.engine.submitInstruction({
      message: "new turn", encoded: Buffer.from("new turn\n"), source: "orchestrator", instructionId: "new",
    });
    expect(f.writes).toEqual([]);
    ledger.resolve({ completedTurns: 2, canonicalTurns: 2, turns: [] });
    await reconciliation;
    await expect(submission).resolves.toMatchObject({ state: "rendered", expectedTurn: 3 });
    expect(transcripts.readCompletionLedger).toHaveBeenCalledOnce();
    expect(f.engine.waitResult(3).status).not.toBe("completed");
    expect(f.writes).toHaveLength(1);
  });

  it("refuses a future observation ordinal until the preceding turns can be observed", async () => {
    const f = harness({ provider: "claude" });
    f.observeProviderTurns.mockResolvedValueOnce({
      sessionId: f.record.id, provider: "claude", turnNumber: 2,
      turns: [{ providerTurnId: "second", providerOccurredAt: "2026-08-20T09:00:02.000Z",
        text: "second", transport: "provider-native" }],
    });
    await f.engine.reconcileCanonicalTurns();
    expect(f.engine.completedTurns).toBe(0);
    expect(f.commitProviderTurns).not.toHaveBeenCalled();
    f.captureProviderTurns.mockResolvedValueOnce([
      { text: "first", data: { transport: "provider-native" } },
      { text: "second", data: { transport: "provider-native" } },
    ]);
    await f.engine.reconcileCanonicalTurns();
    expect(f.engine.completedTurns).toBe(2);
    expect(f.engine.canonicalTurns).toBe(2);
  });
  it("never settles an instruction from a turn completed before it was rendered", () => {
    const { engine, observations, replay } = harness();
    const now = "2026-08-20T09:01:00.000Z";

    engine.recordCompletion(1, "older answer", "provider-transcript");
    engine.noteRenderedInstruction({ instructionId: "i-1", expectedTurn: 2, renderedAt: now });
    observations.activity = "working";
    engine.appendOutput(Buffer.from("newer turn"), replay);

    expect(engine.waitResult(1)).toMatchObject({ status: "working" });
  });

  describe("submit verification", () => {
    const ENTER = Buffer.from("\u001b[13u");
    const instruction = (instructionId = "i-standby") => ({
      message: "Standby. Reply with one line confirming you are on standby.",
      encoded: Buffer.from("\u001b[200~Standby. Reply with one line confirming you are on standby.\u001b[201~\u001b[13u"),
      submitKey: ENTER,
      source: "orchestrator" as const,
      instructionId,
    });

    function idleHarness() {
      vi.useFakeTimers();
      const h = harness();
      h.observations.activity = "awaiting-input";
      h.engine.appendOutput(Buffer.from("› Ask Codex to do anything"), h.replay);
      return h;
    }

    it("resumes a rendered guarded instruction after the bounded hold window without rewriting or resetting presses", async () => {
      const { engine, observations, writes } = idleHarness(); let held = true;
      await engine.submitInstruction({ ...instruction(), admission: async (apply) => apply(),
        beforeResubmit: () => { if (held) throw new WakeHeldError("wake-operator-active"); } });
      observations.composer = { occupied: true, modalOpen: false, content: "Standby. Reply with one line" };
      await vi.advanceTimersByTimeAsync(60_000); expect(writes).toHaveLength(1);
      held = false; engine.verifyInstructionSubmission("different-instruction");
      await vi.advanceTimersByTimeAsync(3_000); expect(writes).toHaveLength(1);
      engine.verifyInstructionSubmission("i-standby"); await vi.advanceTimersByTimeAsync(1_500);
      expect(writes).toHaveLength(2); expect(writes[1]).toEqual(ENTER);
      engine.verifyInstructionSubmission("i-standby"); await vi.advanceTimersByTimeAsync(6_000);
      expect(writes).toHaveLength(3); expect(writes[2]).toEqual(ENTER);
      engine.verifyInstructionSubmission("i-standby"); await vi.advanceTimersByTimeAsync(60_000);
      expect(writes).toHaveLength(3);
    });

    it("does not press or re-arm from a delayed admission after the engine releases its timers", async () => {
      const { engine, observations, writes } = idleHarness();
      let pause = false; const gate = deferred<void>();
      await engine.submitInstruction({ ...instruction(), admission: async (apply) => { if (pause) await gate.promise; return apply(); } });
      observations.composer = { occupied: true, modalOpen: false, content: "Standby. Reply with one line" };
      pause = true; await vi.advanceTimersByTimeAsync(1_500); expect(writes).toHaveLength(1);
      engine.releaseTimers(); gate.resolve(); await vi.advanceTimersByTimeAsync(60_000);
      expect(writes).toHaveLength(1);
    });

    it("presses Enter again when the composer still shows the instruction it wrote", async () => {
      const { engine, observations, writes, effects } = idleHarness();
      await expect(engine.submitInstruction(instruction())).resolves.toMatchObject({ state: "rendered" });
      expect(writes).toHaveLength(1);
      // The screen from MIK-260: the text landed, the Enter did not.
      observations.composer = { occupied: true, modalOpen: false, content: "Standby. Reply with one line confirming you are on" };

      await vi.advanceTimersByTimeAsync(1_500);
      expect(writes).toHaveLength(2);
      expect(writes[1]).toEqual(ENTER);
      expect(effects.appendEvent).toHaveBeenCalledWith("session.input", expect.objectContaining({
        source: "broker", resubmit: true, instructionId: "i-standby",
      }));

      // The press worked: the composer cleared, so nothing more is pressed.
      observations.composer = { occupied: false, modalOpen: false };
      await vi.advanceTimersByTimeAsync(1_500);
      expect(writes).toHaveLength(2);
    });

    it("stops after two extra presses and says so", async () => {
      const { engine, observations, writes } = idleHarness();
      await engine.submitInstruction(instruction());
      observations.composer = { occupied: true, modalOpen: false, content: "Standby. Reply with one line" };

      await vi.advanceTimersByTimeAsync(1_500 * 4);
      expect(writes).toHaveLength(3);
      expect(engine.projectTruth()).toMatchObject({ pendingInstructions: 1, composerOccupied: true });
    });

    it("never submits text it did not write", async () => {
      const { engine, observations, writes } = idleHarness();
      await engine.submitInstruction(instruction());
      observations.composer = { occupied: true, modalOpen: false, content: "the operator typed this draft" };

      await vi.advanceTimersByTimeAsync(1_500 * 3);
      expect(writes).toHaveLength(1);
    });

    it("never presses Enter at a dialog, but checks again once it clears", async () => {
      const { engine, observations, writes } = idleHarness();
      await engine.submitInstruction(instruction());
      observations.composer = { occupied: true, modalOpen: true, content: "Standby. Reply with one line" };
      await vi.advanceTimersByTimeAsync(1_500 * 2);
      expect(writes).toHaveLength(1);

      observations.composer = { occupied: true, modalOpen: false, content: "Standby. Reply with one line" };
      await vi.advanceTimersByTimeAsync(1_500);
      expect(writes).toHaveLength(2);
      expect(writes[1]).toEqual(ENTER);
    });

    it("never presses Enter on a hint-only reading", async () => {
      const { engine, observations, writes } = idleHarness();
      await engine.submitInstruction(instruction());
      observations.composer = { occupied: true, modalOpen: false, evidence: "tab to queue message" };
      await vi.advanceTimersByTimeAsync(1_500 * 3);
      expect(writes).toHaveLength(1);
    });

    it("gives up checking a dialog that never clears", async () => {
      const { engine, observations, writes } = idleHarness();
      await engine.submitInstruction(instruction());
      observations.composer = { occupied: true, modalOpen: true, content: "Standby. Reply with one line" };
      await vi.advanceTimersByTimeAsync(1_500 * 12);
      observations.composer = { occupied: true, modalOpen: false, content: "Standby. Reply with one line" };
      await vi.advanceTimersByTimeAsync(1_500 * 2);
      expect(writes).toHaveLength(1);
    });

    it("waits out a running turn before deciding", async () => {
      const { engine, observations, replay, writes } = idleHarness();
      await engine.submitInstruction(instruction());
      observations.composer = { occupied: true, modalOpen: false, content: "Standby. Reply with one line" };
      observations.activity = "working";
      engine.appendOutput(Buffer.from("Working"), replay);
      await vi.advanceTimersByTimeAsync(1_500);
      expect(writes).toHaveLength(1);

      observations.activity = "awaiting-input";
      engine.appendOutput(Buffer.from("idle again"), replay);
      await vi.advanceTimersByTimeAsync(1_500);
      expect(writes).toHaveLength(2);
      expect(writes[1]).toEqual(ENTER);
    });

    it("accepts a provider's large-paste placeholder as the instruction it wrote", async () => {
      const { engine, observations, writes } = idleHarness();
      const message = `Review every file in this list:\n${"- src/file.ts\n".repeat(80)}`;
      await engine.submitInstruction({ ...instruction(), message });
      observations.composer = { occupied: true, modalOpen: false, content: "[Pasted Content 1125 chars]" };

      await vi.advanceTimersByTimeAsync(1_500);
      expect(writes).toHaveLength(2);
    });
  });

  it("holds delivery at a provider modal without writing", async () => {
    const { engine, observations, writes } = harness();
    observations.composer = { occupied: false, modalOpen: true };
    const input = {
      message: "continue after approval",
      encoded: Buffer.from("continue after approval\n"),
      source: "orchestrator" as const,
      instructionId: "i-1",
    };

    expect(await engine.submitInstruction(input)).toEqual({
      state: "queued",
      hold: "provider-modal",
      detail: DELIVERY_HOLD_DETAIL["provider-modal"],
      at: expect.any(String),
    });
    expect(writes).toEqual([]);
  });

  it("holds delivery at an occupied composer without writing", async () => {
    const { engine, observations, writes } = harness();
    observations.composer = { occupied: true, modalOpen: false };

    expect(await engine.submitInstruction({
      message: "do not overwrite this draft",
      encoded: Buffer.from("do not overwrite this draft\n"),
      source: "orchestrator",
      instructionId: "i-2",
    })).toEqual({
      state: "queued",
      hold: "composer-occupied",
      detail: DELIVERY_HOLD_DETAIL["composer-occupied"],
      at: expect.any(String),
    });
    expect(writes).toEqual([]);
  });

  it("holds resumed container input through startup without inventing a completed turn", async () => {
    vi.useFakeTimers();
    const { engine, observations, replay, writes } = harness({ executor: "orbstack-container" });
    observations.composer = { modalOpen: false, occupied: false, inputReady: false };
    engine.resetForResume();
    const input = { message: "resume work", encoded: Buffer.from("resume work\n"), source: "orchestrator" as const, instructionId: "resume-input" };
    expect(engine.projectTruth().state).toBe("starting");
    expect((await engine.submitInstruction(input)).state).toBe("queued");
    observations.activity = "working";
    engine.appendOutput(Buffer.from("Resuming session; starting MCP"), replay);
    expect((await engine.submitInstruction(input)).state).toBe("queued");
    observations.activity = "awaiting-input";
    observations.composer = { modalOpen: false, occupied: false, inputReady: true };
    engine.appendOutput(Buffer.from("READY from history; empty composer"), replay);
    await vi.advanceTimersByTimeAsync(3000);
    expect(engine.completedTurns).toBe(0);
    expect(writes).toEqual([]);
    expect(await engine.submitInstruction(input)).toMatchObject({ state: "rendered", expectedTurn: 1 });
  });

  it("reserves a container turn before repaint and records every fast native transition", async () => {
    const { engine, observations, captureProviderTurns, replay, effects, writes } = harness({ executor: "orbstack-container" });
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("empty composer"), replay);
    const input = { message: "first", encoded: Buffer.from("first\n"), source: "orchestrator" as const, instructionId: "first" };
    expect(await engine.submitInstruction(input)).toMatchObject({ state: "rendered", expectedTurn: 1 });
    expect((await engine.submitInstruction({ ...input, instructionId: "second" })).state).toBe("queued");
    expect(writes).toHaveLength(1);
    captureProviderTurns.mockResolvedValueOnce([{ text: "first result", data: { transport: "provider-native" } }]);
    await engine.reconcileCanonicalTurns();
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.map(([event]) => event.state))
      .toEqual(["submitted", "acknowledged", "completed"]);
    expect(await engine.submitInstruction({ ...input, instructionId: "second" })).toMatchObject({ state: "rendered", expectedTurn: 2 });
  });

  it("banks provider transcript turns with canonical provenance", async () => {
    const { engine, observations, captureProviderTurns, replay } = harness();
    observations.activity = "working";
    engine.appendOutput(Buffer.from("working"), replay);
    captureProviderTurns.mockResolvedValue([{
      text: "canonical",
      data: { transport: "provider-native" },
    }]);

    await engine.reconcileCanonicalTurns();

    expect(engine.canonicalTurns).toBe(1);
    expect(engine.waitResult(1)).toMatchObject({
      status: "completed",
      provenance: "provider-transcript",
      text: "canonical",
    });
  });

  it.each(["host", "orbstack-container"] as const)("uses exact Claude transcripts without requiring a recognized spinner (%s)", async (executor) => {
    const { engine, captureProviderTurns, replay } = harness({ provider: "claude", executor });
    engine.appendOutput(Buffer.from("new provider display format"), replay);
    captureProviderTurns.mockResolvedValue([{ text: "native completion", data: { transport: "provider-native" } }]);
    await engine.reconcileCanonicalTurns();
    expect(engine.canonicalTurns).toBe(1);
  });

  it.each([
    ["unlabelled", { text: "ambiguous" }],
    ["terminal replay", { text: "scraped", data: { transport: "terminal-replay-fallback" } }],
  ])("does not reconcile a %s turn as canonical", async (_label, turn) => {
    const { engine, observations, captureProviderTurns, replay } = harness();
    observations.activity = "working";
    engine.appendOutput(Buffer.from("working"), replay);
    captureProviderTurns.mockResolvedValue([turn]);

    await engine.reconcileCanonicalTurns();

    expect(engine.completedTurns).toBe(0);
    expect(engine.canonicalTurns).toBe(0);
    expect(engine.waitResult(1)).toMatchObject({ status: "working", completedTurns: 0 });
  });

  it("cancels pending turn work and releases held delivery on fatal termination", async () => {
    vi.useFakeTimers();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      effects,
      fatalTermination,
      record,
      replay,
    } = harness();

    await engine.submitInstruction({
      message: "finish the task",
      encoded: Buffer.from("finish the task\n"),
      source: "orchestrator",
      instructionId: "pending-rendered",
    });
    expect(captureProviderTurns).toHaveBeenCalledWith(expect.objectContaining({ allowFallback: false }));
    captureProviderTurns.mockClear(); // Initial admission is allowed; fatal output must cancel later work.
    observations.activity = "working";
    engine.appendOutput(Buffer.from("working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("prompt"), replay);
    observations.composer = { modalOpen: true, occupied: false };
    await expect(engine.submitInstruction({
      message: "held follow-up",
      encoded: Buffer.from("held follow-up\n"),
      source: "orchestrator",
      instructionId: "held-follow-up",
    })).resolves.toMatchObject({ state: "queued", hold: "provider-modal" });

    fatalTermination.mockImplementation((_tail, at) => ({
      kind: "provider-fault",
      reason: "provider rejected the request",
      detail: "API Error: 401 authentication_error",
      at,
    }));
    expect(engine.appendOutput(Buffer.from("API Error: 401 authentication_error\n"), replay))
      .toMatchObject({ fatal: true, termination: { kind: "provider-fault" } });

    expect(effects.notifyInstructionState).toHaveBeenLastCalledWith(expect.objectContaining({
      instructionId: "pending-rendered",
      state: "cancelled",
    }));
    expect(effects.notifyDeliveryBoundary).toHaveBeenCalledOnce();
    expect(engine.projectTruth()).toMatchObject({ pendingInstructions: 0 });

    await vi.runAllTimersAsync();
    expect(captureProviderTurns).not.toHaveBeenCalled();
    expect(commitProviderTurns).toHaveBeenCalledWith(expect.objectContaining({ turns: [expect.objectContaining({ transport: "broker-lifecycle", data: expect.objectContaining({ outcome: "cancelled" }) })] }));
    expect(engine.completedTurns).toBe(1);
    expect(engine.canonicalTurns).toBe(0);
    expect(engine.waitResult(1).status).not.toBe("completed");

    record.executionState = "failed";
    await expect(engine.settleForResume(replay())).resolves.toBeUndefined();
    record.executionState = "active";
    engine.resetForResume();
    observations.composer = { modalOpen: false, occupied: false, inputReady: true };
    await expect(engine.submitInstruction({
      message: "work after fatal resume",
      encoded: Buffer.from("work after fatal resume\n"),
      source: "orchestrator",
      instructionId: "post-fatal-resume",
    })).resolves.toMatchObject({ state: "rendered", expectedTurn: 2 });
  });

  it("fences a late fallback receipt after terminal authority rejects its screen", async () => {
    vi.useFakeTimers();
    const lateCommit = deferred<WorkerTurnTranscript[]>();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      record,
      replay,
    } = harness();
    captureProviderTurns.mockResolvedValueOnce([{
      text: "turn rejected by terminal authority",
      data: { transport: "terminal-replay-fallback" },
    }]);
    commitProviderTurns.mockReturnValueOnce(lateCommit.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("finished screen"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(commitProviderTurns).toHaveBeenCalledOnce();

    engine.discardPendingScreenTurns();
    record.executionState = "failed";
    let barrierSettled = false;
    const barrier = engine.settleForResume(replay()).then(() => { barrierSettled = true; });
    await flushMicrotasks();
    expect(barrierSettled).toBe(false);

    lateCommit.resolve([{
      text: "turn rejected by terminal authority",
      data: { transport: "terminal-replay-fallback" },
    }]);
    await expect(barrier).resolves.toBeUndefined();
    expect(engine.completedTurns).toBe(1);
    expect(engine.canonicalTurns).toBe(0);
    expect(engine.waitResult(1)).toMatchObject({ completedTurns: 1 });

    record.executionState = "active";
    engine.resetForResume();
    await expect(engine.submitInstruction({
      message: "new generation work",
      encoded: Buffer.from("new generation work\n"),
      source: "orchestrator",
      instructionId: "after-discarded-commit",
    })).resolves.toMatchObject({ state: "rendered", expectedTurn: 2 });
  });

  it("quiesces a stale native observation before a resumed instruction can reuse its ordinal", async () => {
    const oldObservation = deferred<Array<{ text: string; data: { transport: string } }>>();
    const barrierObservation = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      effects,
      record,
      replay,
    } = harness();
    captureProviderTurns
      .mockReturnValueOnce(oldObservation.promise)
      .mockReturnValueOnce(barrierObservation.promise);
    observations.activity = "working";
    engine.appendOutput(Buffer.from("old generation working"), replay);
    const staleReconcile = engine.reconcileCanonicalTurns();
    expect(captureProviderTurns).toHaveBeenCalledOnce();
    // A visible prompt behind the unbanked reconcile is the same target, not a second ordinal.
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("old generation prompt"), replay);

    engine.releaseTimers();
    record.executionState = "exited";
    engine.stopPendingInstructions();
    const barrier = engine.settleForResume();

    oldObservation.resolve([{
      text: "old generation answer",
      data: { transport: "provider-native" },
    }]);
    await staleReconcile;
    await flushMicrotasks();

    expect(captureProviderTurns).toHaveBeenCalledTimes(2);
    expect(commitProviderTurns).not.toHaveBeenCalled();
    expect(engine.completedTurns).toBe(0);
    expect(effects.notifyInstructionState).not.toHaveBeenCalledWith(
      expect.objectContaining({ state: "completed" }),
    );

    barrierObservation.resolve([{
      text: "old generation answer",
      data: { transport: "provider-native" },
    }]);
    await barrier;

    expect(commitProviderTurns).toHaveBeenCalledOnce();
    expect(engine.completedTurns).toBe(1);
    expect(engine.waitResult(1)).toMatchObject({
      status: "completed",
      text: "old generation answer",
      provenance: "provider-transcript",
    });

    record.executionState = "active";
    record.exitCode = null;
    engine.resetForResume();
    engine.resetReplay("");
    await expect(engine.submitInstruction({
      message: "new generation task",
      encoded: Buffer.from("new generation task\n"),
      source: "orchestrator",
      instructionId: "new-generation",
    })).resolves.toMatchObject({ state: "rendered", expectedTurn: 2 });
    vi.mocked(effects.notifyInstructionState).mockClear();
    vi.mocked(effects.setAttention).mockClear();

    captureProviderTurns.mockResolvedValueOnce([{
      text: "new generation answer",
      data: { transport: "provider-native" },
    }]);
    observations.activity = "working";
    engine.appendOutput(Buffer.from("new generation working"), replay);
    await engine.reconcileCanonicalTurns();

    expect(engine.completedTurns).toBe(2);
    expect(engine.canonicalTurns).toBe(2);
    expect(engine.waitResult(2)).toMatchObject({
      status: "completed",
      text: "new generation answer",
      provenance: "provider-transcript",
    });
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "new-generation"
        && update.state === "completed"
        && update.turn === 2,
    )).toHaveLength(1);
  });

  it("fences a screen capture that returns after a resumed generation starts", async () => {
    vi.useFakeTimers();
    const oldCapture = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      effects,
      record,
      replay,
    } = harness({ provider: "cursor" });
    captureProviderTurns.mockReturnValueOnce(oldCapture.promise);
    observations.activity = "working";
    engine.appendOutput(Buffer.from("old turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("old turn prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();
    expect(engine.completedTurns).toBe(0);

    engine.releaseTimers();
    record.executionState = "exited";
    engine.stopPendingInstructions();
    record.executionState = "active";
    record.exitCode = null;
    engine.resetForResume();
    engine.resetReplay("");
    await engine.submitInstruction({
      message: "new task",
      encoded: Buffer.from("new task\n"),
      source: "orchestrator",
      instructionId: "new-screen-generation",
    });
    vi.mocked(effects.notifyInstructionState).mockClear();
    vi.mocked(effects.setAttention).mockClear();

    oldCapture.resolve([{
      text: "stale screen answer",
      data: { transport: "provider-native" },
    }]);
    await flushMicrotasks();

    expect(engine.completedTurns).toBe(0);
    expect(engine.canonicalTurns).toBe(0);
    expect(engine.projectTruth()).toMatchObject({ pendingInstructions: 1 });
    expect(engine.waitResult(1).status).not.toBe("completed");
    expect(effects.notifyInstructionState).not.toHaveBeenCalled();
    expect(effects.setAttention).not.toHaveBeenCalled();
  });

  it("hands a deferred second screen turn to a fresh capture", async () => {
    vi.useFakeTimers();
    const firstCapture = deferred<Array<{ text: string; data: { transport: string } }>>();
    const secondCapture = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      effects,
      replay,
      writes,
    } = harness({ provider: "cursor" });
    captureProviderTurns
      .mockReturnValueOnce(firstCapture.promise)
      .mockReturnValueOnce(secondCapture.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("first turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("first turn prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    let brokerDeliverySettled = false;
    const brokerDelivery = engine.submitInstruction({
      message: "broker must wait for the first receipt",
      encoded: Buffer.from("broker must wait for the first receipt\n"),
      source: "orchestrator",
      instructionId: "waiting-for-first-receipt",
    }).then((delivery) => { brokerDeliverySettled = true; return delivery; });
    await flushMicrotasks();
    expect(brokerDeliverySettled).toBe(false);
    expect(writes).toEqual([]);

    // A human can enter the next turn while the first screen receipt is still being read.
    // Broker submission now waits for that receipt, so model external input explicitly here.
    engine.noteRenderedInstruction({
      instructionId: "second-turn-instruction",
      expectedTurn: 2,
      renderedAt: "2026-08-20T10:01:00.000Z",
    });
    observations.activity = "working";
    engine.appendOutput(Buffer.from("second turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("second turn prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    firstCapture.resolve([{
      text: "first answer",
      data: { transport: "terminal-replay-fallback" },
    }]);
    await flushMicrotasks();
    await expect(brokerDelivery).resolves.toMatchObject({ state: "queued", hold: "completion-reconcile-pending" });

    expect(engine.completedTurns).toBe(1);
    expect(captureProviderTurns).toHaveBeenCalledTimes(2);
    expect(captureProviderTurns.mock.calls.map(([input]) => input.turnNumber)).toEqual([1, 2]);
    expect(engine.waitResult(2).status).not.toBe("completed");
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "second-turn-instruction"
        && update.state === "completed",
    )).toHaveLength(0);

    secondCapture.resolve([{
      text: "second answer",
      data: { transport: "terminal-replay-fallback" },
    }]);
    await flushMicrotasks();

    expect(engine.completedTurns).toBe(2);
    expect(engine.waitResult(2)).toMatchObject({ status: "completed", text: "second answer" });
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "second-turn-instruction"
        && update.state === "completed"
        && update.turn === 2,
    )).toHaveLength(1);
  });

  it("retains a deferred screen high-water mark across single-turn capture handoffs", async () => {
    vi.useFakeTimers();
    const firstCapture = deferred<Array<{ text: string; data: { transport: string } }>>();
    const secondCapture = deferred<Array<{ text: string; data: { transport: string } }>>();
    const thirdCapture = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      effects,
      replay,
      writes,
    } = harness({ provider: "cursor" });
    captureProviderTurns
      .mockReturnValueOnce(firstCapture.promise)
      .mockReturnValueOnce(secondCapture.promise)
      .mockReturnValueOnce(thirdCapture.promise);

    await expect(engine.submitInstruction({
      message: "run the first turn",
      encoded: Buffer.from("run the first turn\n"),
      source: "orchestrator",
      instructionId: "high-water-first",
    })).resolves.toMatchObject({ state: "rendered", expectedTurn: 1 });
    observations.activity = "working";
    engine.appendOutput(Buffer.from("first turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("first turn prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    // External input preserves the screen backlog scenario while broker admission is fenced.
    engine.noteRenderedInstruction({
      instructionId: "high-water-second",
      expectedTurn: 2,
      renderedAt: "2026-08-20T10:01:00.000Z",
    });
    observations.activity = "working";
    engine.appendOutput(Buffer.from("second turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("second turn prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);

    const writesBeforeHeldThird = writes.length;
    await expect(engine.submitInstruction({
      message: "do not render while turn two is owed",
      encoded: Buffer.from("do not render while turn two is owed\n"),
      source: "orchestrator",
      instructionId: "held-third-turn",
    })).resolves.toMatchObject({ state: "queued", hold: "completion-evidence-pending" });
    expect(writes).toHaveLength(writesBeforeHeldThird);

    engine.noteRenderedInstruction({
      instructionId: "externally-rendered-third",
      expectedTurn: 3,
      renderedAt: "2026-08-20T10:02:00.000Z",
    });
    observations.activity = "working";
    engine.appendOutput(Buffer.from("third external turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("third external turn prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    firstCapture.resolve([{
      text: "first answer",
      data: { transport: "terminal-replay-fallback" },
    }]);
    await flushMicrotasks();
    expect(engine.completedTurns).toBe(1);

    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledTimes(2);
    expect(captureProviderTurns.mock.calls[1]?.[0].turnNumber).toBe(2);
    secondCapture.resolve([{
      text: "second answer",
      data: { transport: "terminal-replay-fallback" },
    }]);
    await flushMicrotasks();

    expect(engine.completedTurns).toBe(2);
    expect(engine.waitResult(2).status).not.toBe("completed");
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "high-water-second"
        && update.state === "completed"
        && update.turn === 2,
    )).toHaveLength(1);

    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledTimes(3);
    expect(captureProviderTurns.mock.calls[2]?.[0].turnNumber).toBe(3);
    thirdCapture.resolve([{
      text: "third answer",
      data: { transport: "terminal-replay-fallback" },
    }]);
    await flushMicrotasks();

    expect(captureProviderTurns.mock.calls.map(([input]) => input.turnNumber)).toEqual([1, 2, 3]);
    expect(engine.completedTurns).toBe(3);
    expect(engine.waitResult(3)).toMatchObject({ status: "completed", text: "third answer" });
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "high-water-first"
        && update.state === "completed"
        && update.turn === 1,
    )).toHaveLength(1);
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "externally-rendered-third"
        && update.state === "completed"
        && update.turn === 3,
    )).toHaveLength(1);
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "held-third-turn"
        && update.state === "completed",
    )).toHaveLength(0);
  });

  it("does not reserve a phantom turn when terminal done follows the banked native end", async () => {
    vi.useFakeTimers();
    const gate = deferred<void>();
    let active = true;
    const f = harness({}, { workCycle: () => ({ id: 1, active }) });
    const end = new Date().toISOString();
    f.commitProviderTurns.mockImplementation(async observation => observation.turns.map(turn => ({ text: turn.text,
      data: { transport: turn.transport, semanticTurnId: `codex:${turn.providerTurnId}` } })));
    f.observeProviderTurns.mockImplementation(async input => ({
      sessionId: input.sessionId, provider: input.provider, turnNumber: input.turnNumber,
      nativeSourceAvailable: true, nativeSourceStatus: "available", nativeActivity: "idle",
      nativeActivityEvidence: { id: "end:one", kind: "task_complete", occurredAt: end, providerTurnId: "one" },
      turns: input.turnNumber === 1 ? [{ providerTurnId: "one", providerOccurredAt: end,
        text: "adoption acknowledged", transport: "provider-native" }] : [],
    }));
    vi.mocked(f.effects.appendEvent).mockImplementation(type => type === "session.turn_reconciled" ? gate.promise : Promise.resolve());
    f.observations.activity = "working";
    f.engine.appendOutput(Buffer.from("adoption working"), f.replay);
    const reconcile = f.engine.reconcileCanonicalTurns();
    await flushMicrotasks();
    expect(f.engine.completedTurns).toBe(1);
    active = false;
    f.observations.activity = "awaiting-input";
    f.engine.appendOutput(Buffer.from("late adoption done"), f.replay);
    await vi.advanceTimersByTimeAsync(200);
    gate.resolve(); await reconcile;
    await vi.advanceTimersByTimeAsync(2000);
    expect(f.engine.completedTurns).toBe(1);
    await expect(f.engine.readyForInstruction()).resolves.toBe(true);
    await expect(f.engine.submitInstruction({ instructionId: "ordinary-after-adoption", message: "ordinary follow-up", encoded: Buffer.from("ordinary follow-up\r"), source: "broker" }))
      .resolves.toMatchObject({ state: "rendered", expectedTurn: 2 });
    expect(f.writes).toHaveLength(1);
  });

  it("re-arms a later screen turn after a committed reconcile releases ownership", async () => {
    vi.useFakeTimers();
    const reconciledEvent = deferred<void>();
    const {
      engine,
      observations,
      captureProviderTurns,
      effects,
      replay,
    } = harness();
    captureProviderTurns
      .mockResolvedValueOnce([{
        text: "first canonical answer",
        data: { transport: "provider-native" },
      }])
      .mockResolvedValueOnce([{
        text: "second screen answer",
        data: { transport: "terminal-replay-fallback" },
      }]);
    vi.mocked(effects.appendEvent).mockImplementation((type) =>
      type === "session.turn_reconciled" ? reconciledEvent.promise : Promise.resolve());

    observations.activity = "working";
    engine.appendOutput(Buffer.from("first turn still looked busy"), replay);
    const reconcile = engine.reconcileCanonicalTurns();
    await flushMicrotasks();

    expect(engine.completedTurns).toBe(1);
    expect(effects.appendEvent).toHaveBeenCalledWith(
      "session.turn_reconciled",
      expect.objectContaining({ completionTarget: 1 }),
    );
    // This input is external: a broker render must await the still-pending completion effects.
    engine.noteRenderedInstruction({
      instructionId: "post-reconcile-second-turn",
      expectedTurn: 2,
      renderedAt: "2026-08-20T10:01:00.000Z",
    });

    observations.activity = "working";
    engine.appendOutput(Buffer.from("second turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("second turn prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    reconciledEvent.resolve();
    await reconcile;

    expect(engine.completedTurns).toBe(1);
    expect(engine.waitResult(2).status).not.toBe("completed");
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "post-reconcile-second-turn"
        && update.state === "completed",
    )).toHaveLength(0);

    await vi.advanceTimersByTimeAsync(200);
    await flushMicrotasks();

    expect(captureProviderTurns).toHaveBeenCalledTimes(2);
    expect(captureProviderTurns.mock.calls.map(([input]) => input.turnNumber)).toEqual([1, 2]);
    expect(engine.completedTurns).toBe(2);
    expect(engine.waitResult(2)).toMatchObject({
      status: "completed",
      text: "second screen answer",
    });
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "post-reconcile-second-turn"
        && update.state === "completed"
        && update.turn === 2,
    )).toHaveLength(1);
  });

  it("advances later screen deferrals behind the same unbanked reconcile", async () => {
    vi.useFakeTimers();
    const reconcileCapture = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      effects,
      replay,
    } = harness();
    captureProviderTurns
      .mockReturnValueOnce(reconcileCapture.promise)
      .mockResolvedValueOnce([{
        text: "second screen answer",
        data: { transport: "terminal-replay-fallback" },
      }]);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("reconcile still reading turn one"), replay);
    const reconcile = engine.reconcileCanonicalTurns();
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("first visible prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    engine.noteRenderedInstruction({
      instructionId: "pre-commit-second-turn",
      expectedTurn: 2,
      renderedAt: "2026-08-20T10:03:00.000Z",
    });
    observations.activity = "working";
    engine.appendOutput(Buffer.from("second external turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("second external prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    reconcileCapture.resolve([{
      text: "first canonical answer",
      data: { transport: "provider-native" },
    }]);
    await reconcile;

    expect(engine.completedTurns).toBe(1);
    await vi.advanceTimersByTimeAsync(200);
    await flushMicrotasks();

    expect(captureProviderTurns).toHaveBeenCalledTimes(2);
    expect(captureProviderTurns.mock.calls.map(([input]) => input.turnNumber)).toEqual([1, 2]);
    expect(engine.completedTurns).toBe(2);
    expect(engine.waitResult(2)).toMatchObject({
      status: "completed",
      text: "second screen answer",
    });
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "pre-commit-second-turn"
        && update.state === "completed"
        && update.turn === 2,
    )).toHaveLength(1);
  });

  it("fences owner-free preview and model reads across a capture ownership cycle", async () => {
    const oldTranscript = deferred<Array<{ role: "assistant"; text: string }>>();
    const oldModel = deferred<NonNullable<SessionRecord["observedModel"]>>();
    const preview: WorkerTurnPreviewPort = {
      preview: (input) => {
        const text = input.transcript?.at(-1)?.text;
        if (text === "fresh canonical answer") {
          return { kind: "assistant", text: "fresh preview" };
        }
        if (text === "stale transcript answer") {
          return { kind: "assistant", text: "stale preview" };
        }
        return { kind: "none", text: "" };
      },
    };
    const {
      engine,
      observations,
      captureProviderTurns,
      readObservedModel,
      readTranscriptMessages,
      record,
      replay,
    } = harness({}, { preview });
    const freshModel = {
      model: "gpt-5.6-sol",
      effort: "high" as const,
      observedAt: "2026-08-20T10:01:00.000Z",
    };
    readTranscriptMessages.mockReturnValueOnce(oldTranscript.promise);
    readObservedModel
      .mockReturnValueOnce(oldModel.promise)
      .mockResolvedValueOnce(freshModel);
    captureProviderTurns.mockResolvedValueOnce([{
      text: "fresh canonical answer",
      data: { transport: "provider-native" },
    }]);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("working"), replay);
    observations.activity = "needs-input";
    engine.appendOutput(Buffer.from("old modal frame"), replay);
    expect(readTranscriptMessages).toHaveBeenCalledOnce();
    expect(readObservedModel).toHaveBeenCalledOnce();

    await engine.reconcileCanonicalTurns();

    expect(record.latestPreview).toBe("fresh preview");
    expect(record.latestPreviewKind).toBe("assistant");
    expect(record.observedModel).toEqual(freshModel);
    expect(readObservedModel.mock.calls.map(([input]) => input.turnNumber)).toEqual([0, 1]);

    oldTranscript.resolve([{ role: "assistant", text: "stale transcript answer" }]);
    oldModel.resolve({
      model: "stale-model",
      effort: "low",
      observedAt: "2026-08-20T09:59:00.000Z",
    });
    await flushMicrotasks();

    expect(record.latestPreview).toBe("fresh preview");
    expect(record.observedModel).toEqual(freshModel);
  });

  it("persists prompt provenance and leaves terminal-only prose unattributed for Fleet unread", async () => {
    const prompt = harness({}, { preview: { preview: conversationPreview } });
    prompt.readTranscriptMessages.mockResolvedValue([{ role: "user", text: "A user's prompt with no assistant reply" }]);
    prompt.observations.activity = "needs-input";
    prompt.engine.appendOutput(Buffer.from("Tip: Try the Desktop app."), prompt.replay);
    await flushMicrotasks();
    expect(prompt.record.latestPreview).toBe("A user's prompt with no assistant reply");
    expect(prompt.record.latestPreviewKind).toBe("prompt");

    const terminal = harness({}, { preview: { preview: conversationPreview } });
    terminal.readTranscriptMessages.mockResolvedValue([]);
    terminal.observations.activity = "needs-input";
    terminal.engine.appendOutput(Buffer.from("I found a useful result in the terminal."), terminal.replay);
    await flushMicrotasks();
    expect(terminal.record.latestPreview).toBe("I found a useful result in the terminal.");
    expect(terminal.record.latestPreviewKind).toBeUndefined();
  });

  it("does not recapture a deferred turn already covered by a multi-turn capture", async () => {
    vi.useFakeTimers();
    const firstCapture = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      effects,
      replay,
    } = harness({ provider: "cursor" });
    captureProviderTurns.mockReturnValueOnce(firstCapture.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("first turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("first turn prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    // Native capture may cover later human input even while the first receipt is unresolved.
    engine.noteRenderedInstruction({
      instructionId: "covered-second-turn",
      expectedTurn: 2,
      renderedAt: "2026-08-20T10:01:00.000Z",
    });
    observations.activity = "working";
    engine.appendOutput(Buffer.from("second turn working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("second turn prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);

    firstCapture.resolve([
      { text: "first native answer", data: { transport: "provider-native" } },
      { text: "second native answer", data: { transport: "provider-native" } },
    ]);
    await flushMicrotasks();
    await vi.advanceTimersByTimeAsync(500);

    expect(captureProviderTurns).toHaveBeenCalledOnce();
    expect(engine.completedTurns).toBe(2);
    expect(engine.canonicalTurns).toBe(2);
    expect(engine.waitResult(2)).toMatchObject({ status: "completed", text: "second native answer" });
    expect(vi.mocked(effects.notifyInstructionState).mock.calls.filter(
      ([update]) => update.instructionId === "covered-second-turn"
        && update.state === "completed"
        && update.turn === 2,
    )).toHaveLength(1);
  });

  it("banks an enqueued stale receipt but fences every generation-local effect", async () => {
    vi.useFakeTimers();
    const commitGate = deferred<WorkerTurnTranscript[]>();
    const preview: WorkerTurnPreviewPort = {
      preview: vi.fn(() => ({ kind: "assistant" as const, text: "must stay fenced" })),
    };
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      effects,
      readObservedModel,
      replay,
    } = harness({ provider: "cursor" }, { preview });
    captureProviderTurns.mockResolvedValueOnce([
      { text: "old one", data: { transport: "provider-native" } },
      { text: "old two", data: { transport: "provider-native" } },
    ]);
    commitProviderTurns.mockReturnValueOnce(commitGate.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("old work"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("old prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(commitProviderTurns).toHaveBeenCalledOnce();

    let settled = false;
    const settlement = engine.settlePendingTurnCommit().then(() => { settled = true; });
    await flushMicrotasks();
    expect(settled).toBe(false);

    engine.releaseTimers();
    await expect(engine.submitInstruction({
      message: "new generation work",
      encoded: Buffer.from("new generation work\n"),
      source: "orchestrator",
      instructionId: "after-stale-commit",
    })).resolves.toMatchObject({ state: "queued", hold: "completion-commit-pending" });
    // Automatic admission cannot get past an uncommitted receipt. External input can still be
    // observed in the new generation, and the old receipt must never complete that instruction.
    engine.noteRenderedInstruction({
      instructionId: "after-stale-commit",
      expectedTurn: 3,
      renderedAt: "2026-08-20T10:01:00.000Z",
    });
    vi.mocked(effects.notifyInstructionState).mockClear();
    vi.mocked(effects.setAttention).mockClear();
    vi.mocked(preview.preview).mockClear();
    readObservedModel.mockClear();

    commitGate.resolve([
      { text: "old one", data: { transport: "provider-native" } },
      { text: "old two", data: { transport: "provider-native" } },
    ]);
    await settlement;
    await flushMicrotasks();

    expect(settled).toBe(true);
    expect(engine.completedTurns).toBe(2);
    expect(engine.waitResult(2)).toMatchObject({
      status: "waiting",
      text: "old two",
      provenance: "provider-transcript",
    });
    expect(engine.waitResult(3).status).not.toBe("completed");
    expect(effects.notifyInstructionState).not.toHaveBeenCalledWith(
      expect.objectContaining({ instructionId: "after-stale-commit", state: "completed" }),
    );
    expect(preview.preview).not.toHaveBeenCalled();
    expect(readObservedModel).not.toHaveBeenCalled();
    expect(effects.setAttention).not.toHaveBeenCalled();
  });

  it("clears a definite synchronous commit failure and uses terminal fallback", async () => {
    vi.useFakeTimers();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      replay,
      writes,
    } = harness({ provider: "cursor" });
    captureProviderTurns.mockResolvedValue([{
      text: "candidate",
      data: { transport: "provider-native" },
    }]);
    commitProviderTurns.mockImplementationOnce(() => {
      throw new Error("commit did not start");
    });

    observations.activity = "working";
    engine.appendOutput(Buffer.from("fallback work"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("fallback prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    await flushMicrotasks();

    await expect(engine.settlePendingTurnCommit()).resolves.toBeUndefined();
    expect(engine.completedTurns).toBe(1);
    expect(engine.waitResult(1)).toMatchObject({
      status: "completed",
      provenance: "terminal-replay",
      text: "fallback workfallback prompt",
    });
  });

  it("poisons an indeterminate asynchronous commit failure without reusing its ordinal", async () => {
    vi.useFakeTimers();
    const failure = new Error("write rejected after enqueue");
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      effects,
      replay,
      writes,
    } = harness({ provider: "cursor" });
    captureProviderTurns.mockResolvedValue([{
      text: "possibly durable",
      data: { transport: "provider-native" },
    }]);
    const commit = deferred<WorkerTurnTranscript[]>();
    commitProviderTurns.mockReturnValueOnce(commit.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("indeterminate work"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("indeterminate prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    await flushMicrotasks();
    await expect(engine.submitInstruction({ message: "held before failure", encoded: Buffer.from("held"),
      source: "orchestrator", instructionId: "held-before-failure" }))
      .resolves.toMatchObject({ state: "queued", hold: "completion-commit-pending" });
    vi.mocked(effects.notifyDeliveryBoundary).mockClear();
    commit.reject(failure);
    await flushMicrotasks();
    expect(effects.notifyDeliveryBoundary).toHaveBeenCalled();

    await expect(engine.settlePendingTurnCommit()).rejects.toBe(failure);
    expect(engine.completedTurns).toBe(0);
    await expect(engine.submitInstruction({
      message: "must not reuse one",
      encoded: Buffer.from("must not reuse one\n"),
      source: "orchestrator",
      instructionId: "after-rejected-commit",
    })).resolves.toMatchObject({ state: "undelivered", hold: "completion-commit-failed" });
    expect(writes).toEqual([]);
  });

  it.each([
    ["empty", []],
    ["partial", [{ text: "only first", data: { transport: "provider-native" } }]],
  ])("poisons an %s successful receipt and banks only its exact prefix", async (_label, receipt) => {
    vi.useFakeTimers();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      replay,
      writes,
    } = harness({ provider: "cursor" });
    captureProviderTurns.mockResolvedValue([
      { text: "first candidate", data: { transport: "provider-native" } },
      { text: "second candidate", data: { transport: "provider-native" } },
    ]);
    commitProviderTurns.mockResolvedValueOnce(receipt);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("receipt work"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("receipt prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    await flushMicrotasks();

    await expect(engine.settlePendingTurnCommit()).rejects.toThrow(
      "Provider turn commit receipt did not account for every reserved ordinal",
    );
    expect(engine.completedTurns).toBe(receipt.length);
    if (receipt.length === 1) {
      expect(engine.waitResult(1)).toMatchObject({ status: "completed", text: "only first" });
    }
    await expect(engine.submitInstruction({
      message: "after poisoned receipt",
      encoded: Buffer.from("after poisoned receipt\n"),
      source: "orchestrator",
      instructionId: `after-${_label}-receipt`,
    })).resolves.toMatchObject({ state: "undelivered", hold: "completion-commit-failed" });
    expect(writes).toEqual([]);
  });

  it("drains deferred old-generation high-water before exposing resumed input", async () => {
    vi.useFakeTimers();
    const firstCommit = deferred<WorkerTurnTranscript[]>();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      record,
      replay,
    } = harness();
    captureProviderTurns
      .mockResolvedValueOnce([{
        text: "old first",
        data: { transport: "provider-native" },
      }])
      .mockResolvedValueOnce([{
        text: "old deferred second",
        data: { transport: "provider-native" },
      }]);
    commitProviderTurns.mockReturnValueOnce(firstCommit.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("first work"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("first prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(commitProviderTurns).toHaveBeenCalledOnce();

    observations.activity = "working";
    engine.appendOutput(Buffer.from("second work"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("second prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    record.executionState = "exited";
    engine.releaseTimers();
    let barrierSettled = false;
    const barrier = engine.settleForResume().then(() => { barrierSettled = true; });
    await flushMicrotasks();
    expect(barrierSettled).toBe(false);

    firstCommit.resolve([{
      text: "old first",
      data: { transport: "provider-native" },
    }]);
    await barrier;

    expect(barrierSettled).toBe(true);
    expect(captureProviderTurns.mock.calls.map(([input]) => input.turnNumber)).toEqual([1, 2]);
    expect(commitProviderTurns).toHaveBeenCalledTimes(2);
    expect(engine.completedTurns).toBe(2);
    expect(engine.waitResult(2)).toMatchObject({
      status: "completed",
      text: "old deferred second",
    });

    record.executionState = "active";
    record.exitCode = null;
    engine.resetForResume();
    engine.resetReplay("");
    await expect(engine.submitInstruction({
      message: "new generation first",
      encoded: Buffer.from("new generation first\n"),
      source: "orchestrator",
      instructionId: "after-deferred-barrier",
    })).resolves.toMatchObject({ state: "rendered", expectedTurn: 3 });
  });

  it("releases an empty speculative reconcile without inventing a resume ordinal", async () => {
    const emptyObservation = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      record,
      replay,
    } = harness();
    captureProviderTurns.mockReturnValueOnce(emptyObservation.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("speculative reconcile"), replay);
    const reconcile = engine.reconcileCanonicalTurns();
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    record.executionState = "exited";
    engine.releaseTimers();
    const barrier = engine.settleForResume();
    emptyObservation.resolve([]);

    await reconcile;
    await expect(barrier).resolves.toBeUndefined();
    expect(commitProviderTurns).not.toHaveBeenCalled();
    expect(engine.completedTurns).toBe(0);

    record.executionState = "active";
    record.exitCode = null;
    engine.resetForResume();
    await expect(engine.submitInstruction({
      message: "first real resumed turn",
      encoded: Buffer.from("first real resumed turn\n"),
      source: "orchestrator",
      instructionId: "after-empty-reconcile",
    })).resolves.toMatchObject({ state: "rendered", expectedTurn: 1 });
  });

  it("freezes an armed screen-bank ordinal when resume beats the timer", async () => {
    vi.useFakeTimers();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      record,
      replay,
    } = harness();
    captureProviderTurns.mockResolvedValueOnce([{
      text: "old prompt result",
      data: { transport: "provider-native" },
    }]);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("old work"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("old prompt"), replay);
    expect(captureProviderTurns).not.toHaveBeenCalled();

    record.executionState = "exited";
    await engine.settleForResume();

    expect(captureProviderTurns).toHaveBeenCalledOnce();
    expect(commitProviderTurns).toHaveBeenCalledOnce();
    expect(engine.completedTurns).toBe(1);
    expect(engine.waitResult(1)).toMatchObject({
      status: "completed",
      text: "old prompt result",
    });

    record.executionState = "active";
    record.exitCode = null;
    engine.resetForResume();
    await expect(engine.submitInstruction({
      message: "new work after fast resume",
      encoded: Buffer.from("new work after fast resume\n"),
      source: "orchestrator",
      instructionId: "after-armed-screen-bank",
    })).resolves.toMatchObject({ state: "rendered", expectedTurn: 2 });
  });

  it("drains a screen-proven Codex barrier from frozen replay when native truth never lands", async () => {
    vi.useFakeTimers();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      record,
      replay,
    } = harness();
    captureProviderTurns.mockImplementation(async (input) => input.allowFallback === true
      ? [{ text: input.fallbackText, data: { transport: "terminal-replay-fallback" } }]
      : []);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("old Codex work"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("old Codex fallback answer"), replay);
    record.executionState = "exited";
    const frozenOutgoingReplay = "exact raw outgoing Codex fallback";
    const barrier = engine.settleForResume(frozenOutgoingReplay);
    await vi.runAllTimersAsync();
    await barrier;

    expect(captureProviderTurns.mock.calls.map(([input]) => input.allowFallback))
      .toEqual([false, false, false, true]);
    expect(captureProviderTurns.mock.calls.at(-1)?.[0]).toMatchObject({
      turnNumber: 1,
      fallbackText: frozenOutgoingReplay,
      allowFallback: true,
    });
    expect(commitProviderTurns).toHaveBeenCalledOnce();
    expect(commitProviderTurns.mock.calls[0]?.[0]).toMatchObject({
      turnNumber: 1,
      turns: [{ text: frozenOutgoingReplay, transport: "terminal-replay-fallback" }],
    });
    expect(engine.waitResult(1)).toMatchObject({
      status: "completed",
      provenance: "terminal-replay",
      text: frozenOutgoingReplay,
    });

    record.executionState = "active";
    record.exitCode = null;
    engine.resetForResume();
    engine.resetReplay("");
    await expect(engine.submitInstruction({
      message: "new task after fallback drain",
      encoded: Buffer.from("new task after fallback drain\n"),
      source: "orchestrator",
      instructionId: "after-fallback-barrier",
    })).resolves.toMatchObject({ state: "rendered", expectedTurn: 2 });
  });

  it("keeps distinct fallback evidence for two old screen-proven ordinals", async () => {
    vi.useFakeTimers();
    const firstObservation = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      record,
      replay,
    } = harness();
    let first = true;
    captureProviderTurns.mockImplementation(async (input) => {
      if (first) {
        first = false;
        return firstObservation.promise;
      }
      return input.allowFallback === true
        ? [{ text: input.fallbackText, data: { transport: "terminal-replay-fallback" } }]
        : [];
    });

    observations.activity = "working";
    engine.appendOutput(Buffer.from("turn one working"), () => "turn one working raw");
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("turn one complete"), () => "old@1 exact fallback");
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    observations.activity = "working";
    engine.appendOutput(Buffer.from("turn two working"), () => "turn two working raw");
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("turn two complete"), () => "old@2 exact fallback");
    await vi.advanceTimersByTimeAsync(200);
    expect(captureProviderTurns).toHaveBeenCalledOnce();

    record.executionState = "exited";
    const barrier = engine.settleForResume("latest outgoing raw replay");
    firstObservation.resolve([]);
    await vi.runAllTimersAsync();
    await barrier;

    expect(captureProviderTurns.mock.calls
      .filter(([input]) => input.allowFallback === true)
      .map(([input]) => ({ turnNumber: input.turnNumber, fallbackText: input.fallbackText })))
      .toEqual([
        { turnNumber: 1, fallbackText: "old@1 exact fallback" },
        { turnNumber: 2, fallbackText: "old@2 exact fallback" },
      ]);
    expect(commitProviderTurns.mock.calls.map(([observation]) => ({
      turnNumber: observation.turnNumber,
      text: observation.turns[0]?.text,
    }))).toEqual([
      { turnNumber: 1, text: "old@1 exact fallback" },
      { turnNumber: 2, text: "old@2 exact fallback" },
    ]);
    expect(engine.waitResult(1)).toMatchObject({
      status: "completed",
      text: "old@1 exact fallback",
      provenance: "terminal-replay",
    });
    expect(engine.waitResult(2)).toMatchObject({
      status: "completed",
      text: "old@2 exact fallback",
      provenance: "terminal-replay",
    });

    record.executionState = "active";
    record.exitCode = null;
    engine.resetForResume();
    engine.resetReplay("");
    await expect(engine.submitInstruction({
      message: "new generation after two old turns",
      encoded: Buffer.from("new generation after two old turns\n"),
      source: "orchestrator",
      instructionId: "after-two-screen-fallbacks",
    })).resolves.toMatchObject({ state: "rendered", expectedTurn: 3 });
  });

  it("drains a three-turn screen backlog from oldest exact evidence before publishing done", async () => {
    vi.useFakeTimers();
    const firstObservation = deferred<Array<{ text: string; data: { transport: string } }>>();
    const secondObservation = deferred<Array<{ text: string; data: { transport: string } }>>();
    const thirdObservation = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      commitProviderTurns,
      effects,
      replay,
    } = harness();
    captureProviderTurns
      .mockReturnValueOnce(firstObservation.promise)
      .mockReturnValueOnce(secondObservation.promise)
      .mockReturnValueOnce(thirdObservation.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("turn one working"), replay);
    await expect(engine.submitInstruction({
      message: "wait behind the old backlog",
      encoded: Buffer.from("wait behind the old backlog\n"),
      source: "orchestrator",
      instructionId: "held-through-three-turn-backlog",
    })).resolves.toMatchObject({ state: "queued", hold: "provider-busy" });
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("turn one complete"), () => "old@1 backlog text");
    await vi.advanceTimersByTimeAsync(200);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("turn two working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("turn two complete"), () => "old@2 backlog text");
    await vi.advanceTimersByTimeAsync(200);
    observations.activity = "working";
    engine.appendOutput(Buffer.from("turn three working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("turn three complete"), () => "old@3 backlog text");
    await vi.advanceTimersByTimeAsync(200);

    vi.mocked(effects.setAttention).mockClear();
    vi.mocked(effects.notifyDeliveryBoundary).mockClear();
    firstObservation.resolve([{
      text: "old@1 provider text",
      data: { transport: "provider-native" },
    }]);
    await flushMicrotasks();

    expect(engine.completedTurns).toBe(1);
    expect(captureProviderTurns.mock.calls[1]?.[0]).toMatchObject({
      turnNumber: 2,
      fallbackText: "old@2 backlog text",
    });
    expect(effects.setAttention).not.toHaveBeenCalledWith("done", true);
    expect(effects.notifyDeliveryBoundary).not.toHaveBeenCalled();

    secondObservation.resolve([{
      text: "old@2 backlog text",
      data: { transport: "terminal-replay-fallback" },
    }]);
    await flushMicrotasks();
    expect(engine.completedTurns).toBe(2);
    expect(captureProviderTurns.mock.calls[2]?.[0]).toMatchObject({
      turnNumber: 3,
      fallbackText: "old@3 backlog text",
    });
    expect(effects.setAttention).not.toHaveBeenCalledWith("done", true);
    expect(effects.notifyDeliveryBoundary).not.toHaveBeenCalled();

    thirdObservation.resolve([{
      text: "old@3 backlog text",
      data: { transport: "terminal-replay-fallback" },
    }]);
    await flushMicrotasks();
    expect(engine.completedTurns).toBe(3);
    expect(commitProviderTurns.mock.calls.map(([observation]) => ({
      turnNumber: observation.turnNumber,
      text: observation.turns[0]?.text,
    }))).toEqual([
      { turnNumber: 1, text: "old@1 provider text" },
      { turnNumber: 2, text: "old@2 backlog text" },
      { turnNumber: 3, text: "old@3 backlog text" },
    ]);
    expect(effects.setAttention).toHaveBeenCalledWith("done", true);
    expect(effects.notifyDeliveryBoundary).toHaveBeenCalledOnce();
    expect(engine.waitResult(2)).toMatchObject({ text: "old@2 backlog text" });
    expect(engine.waitResult(3)).toMatchObject({ text: "old@3 backlog text" });
  });

  it("keeps newer working activity ahead while draining older exact evidence", async () => {
    vi.useFakeTimers();
    const oldObservation = deferred<Array<{ text: string; data: { transport: string } }>>();
    const deferredObservation = deferred<Array<{ text: string; data: { transport: string } }>>();
    const {
      engine,
      observations,
      captureProviderTurns,
      effects,
      readObservedModel,
      readTranscriptMessages,
      replay,
      writes,
    } = harness();
    captureProviderTurns
      .mockReturnValueOnce(oldObservation.promise)
      .mockReturnValueOnce(deferredObservation.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("turn one working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("turn one complete"), replay);
    await vi.advanceTimersByTimeAsync(200);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("turn two working"), replay);
    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("turn two complete"), () => "old@2 exact before turn three");
    await vi.advanceTimersByTimeAsync(200);

    // Turn three is live but its latest redraw is temporarily marker-free. `observedWorking` is the
    // only thing protecting its composer, so an old receipt must not clear it or publish Done.
    observations.activity = "working";
    engine.appendOutput(Buffer.from("turn three working"), replay);
    observations.activity = "unknown";
    engine.appendOutput(Buffer.from("turn three marker-free redraw"), replay);
    await expect(engine.submitInstruction({
      message: "must remain behind turn three",
      encoded: Buffer.from("must remain behind turn three\n"),
      source: "orchestrator",
      instructionId: "held-behind-newer-activity",
    })).resolves.toMatchObject({ state: "queued", hold: "completion-evidence-pending" });
    vi.mocked(effects.setAttention).mockClear();
    vi.mocked(effects.notifyDeliveryBoundary).mockClear();
    readObservedModel.mockClear();
    readTranscriptMessages.mockClear();

    oldObservation.resolve([
      { text: "old turn one", data: { transport: "provider-native" } },
    ]);
    await flushMicrotasks();

    expect(engine.completedTurns).toBe(1);
    expect(captureProviderTurns.mock.calls[1]?.[0]).toMatchObject({
      turnNumber: 2,
      fallbackText: "old@2 exact before turn three",
    });
    deferredObservation.resolve([{
      text: "old turn two",
      data: { transport: "provider-native" },
    }]);
    await flushMicrotasks();

    expect(engine.completedTurns).toBe(2);
    expect(effects.setAttention).not.toHaveBeenCalledWith("done", true);
    expect(effects.notifyDeliveryBoundary).not.toHaveBeenCalled();
    expect(readObservedModel).not.toHaveBeenCalled();
    expect(readTranscriptMessages).not.toHaveBeenCalled();
    await expect(engine.submitInstruction({
      message: "still behind turn three",
      encoded: Buffer.from("still behind turn three\n"),
      source: "orchestrator",
      instructionId: "still-held-behind-newer-activity",
    })).resolves.toMatchObject({ state: "queued", hold: "provider-busy" });
    expect(writes).toEqual([]);
  });

  it("does not reserve semantic resume ordinals for incomplete Scout screen claims or timers", async () => {
    vi.useFakeTimers();
    const active = harness({ profile: "scout" });
    active.observations.activity = "working";
    active.engine.appendOutput(Buffer.from("scout working"), active.replay);
    active.observations.activity = "awaiting-input";
    active.engine.appendOutput(Buffer.from("scout screen result"), active.replay);
    vi.advanceTimersByTime(200);
    active.record.executionState = "exited";
    await expect(active.engine.settleForResume("raw active Scout screen"))
      .resolves.toBeUndefined();
    expect(active.captureProviderTurns).not.toHaveBeenCalled();
    expect(active.commitProviderTurns).not.toHaveBeenCalled();
    expect(active.engine.completedTurns).toBe(0);

    const armed = harness({ profile: "scout" });
    armed.observations.activity = "working";
    armed.engine.appendOutput(Buffer.from("armed scout working"), armed.replay);
    armed.observations.activity = "awaiting-input";
    armed.engine.appendOutput(Buffer.from("armed scout screen result"), armed.replay);
    armed.record.executionState = "exited";
    await expect(armed.engine.settleForResume("raw armed Scout screen"))
      .resolves.toBeUndefined();
    expect(armed.captureProviderTurns).not.toHaveBeenCalled();
    expect(armed.commitProviderTurns).not.toHaveBeenCalled();
    expect(armed.engine.completedTurns).toBe(0);
  });

  it("finishes completion effects before releasing queued delivery", async () => {
    vi.useFakeTimers();
    const transcriptGate = deferred<Array<{ role: "assistant"; text: string }>>();
    const modelGate = deferred<NonNullable<SessionRecord["observedModel"]>>();
    const preview: WorkerTurnPreviewPort = {
      preview: vi.fn(() => ({ kind: "none" as const, text: "" })),
    };
    const {
      engine,
      observations,
      captureProviderTurns,
      effects,
      readObservedModel,
      readTranscriptMessages,
      replay,
    } = harness({}, { preview });
    captureProviderTurns.mockResolvedValueOnce([{
      text: "completed first turn",
      data: { transport: "provider-native" },
    }]).mockResolvedValueOnce([]); // Queued redelivery preflight must see no unseen older receipt.
    readTranscriptMessages.mockReturnValueOnce(transcriptGate.promise);
    readObservedModel.mockReturnValueOnce(modelGate.promise);

    observations.activity = "working";
    engine.appendOutput(Buffer.from("first work"), replay);
    await expect(engine.submitInstruction({
      message: "queued second turn",
      encoded: Buffer.from("queued second turn\n"),
      source: "orchestrator",
      instructionId: "queued-after-effects",
    })).resolves.toMatchObject({ state: "queued", hold: "provider-busy" });

    let redelivery: ReturnType<WorkerTurnEngine["submitInstruction"]> | undefined;
    vi.mocked(effects.notifyDeliveryBoundary).mockImplementation(() => {
      redelivery = engine.submitInstruction({
        message: "queued second turn",
        encoded: Buffer.from("queued second turn\n"),
        source: "orchestrator",
        instructionId: "queued-after-effects",
      });
    });
    vi.mocked(effects.setAttention).mockClear();

    observations.activity = "awaiting-input";
    engine.appendOutput(Buffer.from("first prompt"), replay);
    await vi.advanceTimersByTimeAsync(200);
    await flushMicrotasks();

    expect(readTranscriptMessages).toHaveBeenCalledOnce();
    expect(effects.notifyDeliveryBoundary).not.toHaveBeenCalled();
    expect(redelivery).toBeUndefined();

    transcriptGate.resolve([]);
    await flushMicrotasks();
    expect(readObservedModel).toHaveBeenCalledOnce();
    expect(effects.notifyDeliveryBoundary).not.toHaveBeenCalled();

    modelGate.resolve({
      model: "gpt-5.6-sol",
      effort: "high",
      observedAt: "2026-08-20T10:30:00.000Z",
    });
    await flushMicrotasks();
    await expect(redelivery).resolves.toMatchObject({ state: "rendered", expectedTurn: 2 });
    expect(captureProviderTurns).toHaveBeenLastCalledWith(expect.objectContaining({
      allowFallback: false, turnNumber: 2,
    }));

    expect(effects.notifyDeliveryBoundary).toHaveBeenCalledOnce();
    expect(vi.mocked(effects.setAttention).mock.calls.map(([state]) => state))
      .toEqual(["done"]);
    expect(engine.waitResult(2).status).not.toBe("completed");
  });
});

describe("Codex launch attribution", () => {
  it("refuses a markerless same-brief rollout on a live marker-injected launch", async () => {
    const h = await codexLaunchFixture(); roots.push(h.root);
    h.a.providerInstructions = "explicit developer rules";
    h.a.codexActorMarker = true;
    h.a.launchRecord = { mode: "launch", transport: "pty", resolvedAt: h.a.createdAt, executable: "codex",
      args: ["-c", `developer_instructions=${JSON.stringify(`${h.a.providerInstructions}\n\n[cyberdeck-native-session:${h.a.id}]`)}`, "--", "A BRIEF"],
      cwd: h.root, cyberdeckEnv: {}, inheritedEnvCount: 0, truncated: false };
    vi.useFakeTimers();
    const current = harness(h.a, { transcripts: h.store });
    current.engine.noteRenderedInstruction({ instructionId: h.a.initialInstructionId!, expectedTurn: 1, renderedAt: h.a.createdAt });
    await h.metadata("FOREIGN", h.a.createdAt);
    await h.complete("FOREIGN", "A BRIEF");
    await current.engine.reconcileCanonicalTurns();
    expect(current.engine.canonicalTurns).toBe(0);
    expect(await h.store.readCompletionLedger(h.a.id)).toMatchObject({ canonicalTurns: 0, turns: [] });
  });

  it("leaves a metadata-only neighbour unclaimed and binds each live launch to its exact rollout", async () => {
    const h = await codexLaunchFixture(); roots.push(h.root);
    vi.useFakeTimers();
    const nativeRead = vi.spyOn(h.store, "observeProviderTurns");
    const first = harness(h.a, { transcripts: h.store });
    const second = harness(h.b, { transcripts: h.store });
    for (const current of [first, second]) current.engine.noteRenderedInstruction({ instructionId: current.record.initialInstructionId!, expectedTurn: 1, renderedAt: current.record.updatedAt });
    await h.metadata("B", h.a.createdAt);
    first.engine.finishInitialization(true);
    await vi.advanceTimersByTimeAsync(1_500);
    expect(nativeRead).toHaveBeenCalled(); // First-turn progress is polled; exact launch attribution still gates binding.
    expect(first.engine.canonicalTurns).toBe(0);
    expect(second.engine.canonicalTurns).toBe(0);
    await first.engine.reconcileCanonicalTurns();
    await expect(h.store.observeProviderTurns(h.input(h.a))).resolves.toMatchObject({ nativeSourceAvailable: false, turns: [] });
    // A preview or budget read cannot poison the claim before B's identifying prompt arrives.
    expect(await h.store.readTranscriptMessages(h.input(h.a))).toEqual([]);
    expect(await h.store.readProviderBudgetTelemetry(h.input(h.a), "session")).toEqual({});
    await h.complete("B", "B BRIEF");
    await first.engine.reconcileCanonicalTurns();
    expect(first.engine.canonicalTurns).toBe(0);
    await h.metadata("A", h.a.createdAt);
    await h.complete("A", `Launch instruction ${h.a.initialInstructionId}`, true);
    await first.engine.reconcileCanonicalTurns();
    await second.engine.reconcileCanonicalTurns();
    for (const [current, answer] of [[first, "A ANSWER"], [second, "B ANSWER"]] as const) {
      expect(current.engine.canonicalTurns).toBe(1);
      expect(await h.store.readCompletionLedger(current.record.id)).toMatchObject({ canonicalTurns: 1, turns: [{ text: answer }] });
    }
  });
});
