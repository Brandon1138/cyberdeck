import { appendFile, mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { WorkerCoordinationService } from "../../src/broker/worker-coordination.js";
import type { WorkerBudgetObservation } from "../../src/broker/session-registry.js";
import { SessionRecordSchema, type SessionRecord } from "../../src/domain/session.js";
import type { WorkerTruth } from "../../src/domain/worker-truth.js";
import {
  WorkerBudgetDeclarationSchema,
  type WorkerBudgetDeclaration,
} from "../../src/domain/worker-budget.js";
import { WorkerBudgetEnforcer } from "../../src/broker/worker-budget-enforcer.js";
import { WorkerCoordinationStore } from "../../src/persistence/worker-coordination-store.js";
import type { ParsedProviderBudgetTelemetry } from "../../src/runtime/provider-budget-telemetry.js";
import { codexLaunchFixture } from "../fixtures/codex-launch.js";
import { CodexProviderAdapter } from "../../src/providers/codex.js";
import { CodexConversationBindingStore } from "../../src/persistence/codex-conversation-bindings.js";
import { ThreadTranscriptStore } from "../../src/persistence/thread-transcript-store.js";
import { nativeTurnIdentity } from "../../src/orchestration/session/worker-turn-native-state.js";

const BASE_MS = Date.parse("2026-08-24T10:00:00.000Z");
const WORKER_ID = "00000000-0000-4000-8000-000000000161";
const PARENT_ID = "00000000-0000-4000-8000-000000000162";
const controller = {
  controllerId: "orchestrator:fleet:mik-161",
  familyId: "orchestrator:fleet:mik-161",
  scope: { kind: "fleet" as const, scopeId: "fleet:mik-161" },
};
const directories: string[] = [];
type BrokerInstructionInput = {
  actorSessionId: string;
  targetSessionId: string;
  message: string;
  messageId?: string;
};

afterEach(async () => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  await Promise.all(directories.splice(0).map((path) => rm(path, { recursive: true, force: true })));
});

function record(): SessionRecord {
  const timestamp = new Date(BASE_MS).toISOString();
  return SessionRecordSchema.parse({
    id: WORKER_ID,
    provider: "codex",
    cwd: "/tmp/cyberdeck-mik-161",
    detached: true,
    sandbox: "workspace-write",
    name: "budgeted-worker",
    parentSessionId: PARENT_ID,
    kind: "worker",
    generation: 1,
    createdAt: timestamp,
    updatedAt: timestamp,
    executionState: "active",
    attachmentState: "detached",
    pid: 16_161,
    exitCode: null,
    childIds: [],
  });
}

function declaration(
  unit: "percent" | "tokens" | "wall-clock-ms" = "wall-clock-ms",
  amount = 1_000,
): WorkerBudgetDeclaration {
  return WorkerBudgetDeclarationSchema.parse({
    resource: unit === "percent" ? "weekly" : "session",
    allocation: { unit, amount },
  });
}

function workingTruth(): WorkerTruth {
  return {
    state: "working",
    terminal: false,
    completedTurns: 0,
    canonicalTurns: 0,
    pendingInstructions: 0,
    composerOccupied: false,
    modalOpen: false,
    detail: "Provider turn in flight",
  };
}

class FakeRegistry {
  readonly stop = vi.fn(async (_sessionId: string) => undefined);
  private readonly listeners = new Set<(sessionId: string) => void>();
  truth = workingTruth();
  observation: WorkerBudgetObservation = { generation: 1, canonicalTurns: 0 };

  constructor(readonly worker = record()) {}

  get(sessionId: string): SessionRecord {
    if (sessionId !== this.worker.id) throw new Error(`Unknown session ${sessionId}`);
    return this.worker;
  }

  list(): SessionRecord[] {
    return [this.worker];
  }

  onSessionUpdate(listener: (sessionId: string) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  workerTruth(sessionId: string): WorkerTruth {
    this.get(sessionId);
    return this.truth;
  }

  workerBudgetObservation(sessionId: string): WorkerBudgetObservation {
    this.get(sessionId);
    return this.observation;
  }
}

async function harness() {
  const stateDirectory = await mkdtemp(join(tmpdir(), "cyberdeck-budget-enforcer-"));
  directories.push(stateDirectory);
  let nowMs = BASE_MS;
  const store = new WorkerCoordinationStore(stateDirectory);
  const coordination = new WorkerCoordinationService({
    store,
    now: () => new Date(nowMs).toISOString(),
  });
  await coordination.initialize();
  const registry = new FakeRegistry();
  return {
    stateDirectory,
    store,
    coordination,
    registry,
    now: () => nowMs,
    advance(milliseconds: number) { nowMs += milliseconds; },
    async restartCoordination() {
      const restarted = new WorkerCoordinationService({
        store: new WorkerCoordinationStore(stateDirectory),
        now: () => new Date(nowMs).toISOString(),
      });
      await restarted.initialize();
      return restarted;
    },
  };
}

function enforcer(input: {
  registry: FakeRegistry;
  coordination: WorkerCoordinationService;
  now: () => number;
  enqueueBroker?: (input: BrokerInstructionInput) => Promise<unknown>;
  telemetry?: () => Promise<ParsedProviderBudgetTelemetry>;
  credentialSet?: (controllerId: string, workerId: string, credential: {
    leaseToken: string;
    leaseVersion: number;
  }) => void;
}) {
  return new WorkerBudgetEnforcer({
    registry: input.registry,
    coordination: input.coordination,
    instructions: {
      enqueueBroker: (input.enqueueBroker ?? vi.fn(async () => undefined)) as never,
    },
    ...(input.telemetry === undefined
      ? {}
      : {
          transcripts: {
            readProviderBudgetTelemetry: input.telemetry as never,
          },
        }),
    ...(input.credentialSet === undefined
      ? {}
      : { credentials: { set: input.credentialSet } }),
    now: input.now,
    intervalMs: 5_000,
  });
}

async function registerBudget(
  subject: WorkerBudgetEnforcer,
  worker: SessionRecord,
  budget = declaration(),
) {
  await subject.register({
    record: worker,
    name: worker.name ?? worker.id,
    declaration: budget,
    controller,
  });
}

describe("WorkerBudgetEnforcer", () => {
  it("cannot bind a foreign markerless rollout during a marker-injected worker's budget read", async () => {
    const context = await harness();
    const h = await codexLaunchFixture(); directories.push(h.root);
    h.a.providerInstructions = "explicit rules";
    new CodexProviderAdapter().buildLaunchSpec(h.a, "A BRIEF");
    const registry = new FakeRegistry(h.a);
    const telemetry = vi.spyOn(h.store, "readProviderBudgetTelemetry");
    const subject = new WorkerBudgetEnforcer({ registry, coordination: context.coordination,
      instructions: { enqueueBroker: vi.fn(async () => undefined) as never },
      transcripts: h.store, now: context.now });
    try {
      await registerBudget(subject, h.a, declaration("tokens", 1_000));
      await h.metadata("FOREIGN", h.a.createdAt);
      await h.complete("FOREIGN", "A BRIEF");
      await subject.refresh(h.a.id);
      expect(telemetry).toHaveBeenCalledWith(expect.objectContaining({ codexMarkerRequired: true }), "session");
      const bindings = new CodexConversationBindingStore(h.root);
      expect(await bindings.read(h.a.id)).toBeUndefined();
      await h.metadata("OWN", new Date(Date.parse(h.a.createdAt) + 1_000).toISOString());
      await appendFile(join(h.root, "sessions", "2026", "10", "13", "OWN.jsonl"), JSON.stringify({
        type: "turn_context", payload: { developer_instructions: `[cyberdeck-native-session:${h.a.id}]` },
      }) + "\n");
      await h.complete("OWN", "A BRIEF");
      const input = { ...nativeTurnIdentity(h.a), turnNumber: 1, allowFallback: false };
      for (const store of [h.store, new ThreadTranscriptStore(h.root, h.options)]) {
        expect(await store.observeProviderTurns(input)).toMatchObject({ nativeSourceAvailable: true,
          nativeSessionId: "OWN", turns: [{ text: "OWN ANSWER" }] });
      }
      expect(await bindings.read(h.a.id)).toMatchObject({ nativeSessionId: "OWN" });
    } finally { subject.close(); }
  });

  it("writes only four enforcement transitions over 90 minutes and never samples wall time", async () => {
    const context = await harness();
    const enqueueBroker = vi.fn(async () => undefined);
    const telemetry = vi.fn(async () => ({}));
    const subject = enforcer({ ...context, enqueueBroker, telemetry });
    await registerBudget(subject, context.registry.worker, declaration("wall-clock-ms", 5_400_000));
    const append = vi.spyOn(context.store, "append").mockResolvedValue(undefined);
    const observe = vi.spyOn(context.coordination, "observeBudget");
    const check = vi.spyOn(context.coordination, "checkWallClockDeadline");
    vi.useFakeTimers();
    try {
      await subject.start();
      for (let second = 1; second <= 5_400; second++) {
        context.advance(1_000);
        if (second === 5_400) expect(() => subject.assertMayConsume(WORKER_ID)).toThrow(/hard budget/);
        await vi.advanceTimersByTimeAsync(1_000);
        if (second === 4_319) expect(append).not.toHaveBeenCalled();
        if (second === 4_320) expect(enqueueBroker).toHaveBeenCalledOnce();
        if (second === 5_399) expect(context.registry.stop).not.toHaveBeenCalled();
      }
      await vi.advanceTimersByTimeAsync(10_000);
      expect(enqueueBroker).toHaveBeenCalledOnce();
      expect(context.registry.stop).toHaveBeenCalledOnce();
      expect(telemetry).not.toHaveBeenCalled();
      expect(observe).not.toHaveBeenCalled();
      expect(check).toHaveBeenCalledTimes(3); // startup, soft, hard
      expect(append.mock.calls.map(([tx]) => tx.audits?.[0]?.operation)).toEqual(Array(4).fill("budget-enforce"));
    } finally { subject.close(); }
  });

  it("catches up after sleep without waiting out the original timeout or sending a late warning", async () => {
    const context = await harness();
    const enqueueBroker = vi.fn(async () => undefined);
    const subject = enforcer({ ...context, enqueueBroker });
    await registerBudget(subject, context.registry.worker, declaration("wall-clock-ms", 60_000));
    vi.spyOn(context.store, "append").mockResolvedValue(undefined);
    vi.useFakeTimers();
    try {
      await subject.start();
      context.advance(90_000);
      await vi.advanceTimersByTimeAsync(5_000);
      expect(context.registry.stop).toHaveBeenCalledOnce();
      expect(enqueueBroker).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(60_000);
      expect(context.registry.stop).toHaveBeenCalledOnce();
    } finally { subject.close(); }
  });

  it("does not postpone the hard deadline while retrying a failed warning", async () => {
    const context = await harness();
    const enqueueBroker = vi.fn(async () => { throw new Error("offline"); });
    const subject = enforcer({ ...context, enqueueBroker });
    await registerBudget(subject, context.registry.worker);
    vi.spyOn(context.store, "append").mockResolvedValue(undefined);
    vi.useFakeTimers();
    try {
      await subject.start();
      context.advance(800);
      await vi.advanceTimersByTimeAsync(800);
      expect(enqueueBroker).toHaveBeenCalledOnce();
      expect(context.registry.stop).not.toHaveBeenCalled();
      context.advance(200);
      await vi.advanceTimersByTimeAsync(200);
      expect(context.registry.stop).toHaveBeenCalledOnce();
      expect(enqueueBroker).toHaveBeenCalledOnce();
    } finally { subject.close(); }
  });

  it("refuses new durable clock samples even when submitted directly", async () => {
    const context = await harness();
    await registerBudget(enforcer(context), context.registry.worker);
    const append = vi.spyOn(context.store, "append");
    await expect(context.coordination.observeBudget({
      mutationId: "legacy-tick", subjectId: WORKER_ID, reason: "poll",
      measurement: { status: "known", amount: 100, source: "wall-clock", unit: "wall-clock-ms",
        quality: "approximate", observedAt: new Date(BASE_MS + 100).toISOString(), staleAfterMs: 10_000 },
    })).rejects.toThrow(/derived from worker start/);
    expect(append).not.toHaveBeenCalled();
  });

  it("reschedules extensions and applies reductions against elapsed time without observations", async () => {
    const context = await harness();
    const enqueueBroker = vi.fn(async () => undefined);
    const subject = enforcer({ ...context, enqueueBroker });
    await registerBudget(subject, context.registry.worker);
    vi.spyOn(context.store, "append").mockResolvedValue(undefined);
    vi.useFakeTimers();
    try {
      await subject.start();
      context.advance(700);
      await vi.advanceTimersByTimeAsync(700);
      await context.coordination.adjustBudget({ subjectId: WORKER_ID, mutationId: "extend", expectedRevision: 1,
        direction: "extend", amount: 1_000, reason: "more time" });
      context.advance(500);
      await vi.advanceTimersByTimeAsync(500);
      expect(enqueueBroker).not.toHaveBeenCalled();
      expect(context.registry.stop).not.toHaveBeenCalled();
      const reduced = await context.coordination.adjustBudget({ subjectId: WORKER_ID, mutationId: "reduce",
        expectedRevision: 2, direction: "reduce", amount: 900, reason: "less time" });
      expect(reduced.budget).toMatchObject({ measurement: { amount: 1_200 }, enforcement: { state: "hard-reached" } });
      await vi.advanceTimersByTimeAsync(0);
      expect(context.registry.stop).toHaveBeenCalledOnce();
    } finally { subject.close(); }
  });

  it("enforces a silent worker registered before the runtime becomes visible", async () => {
    const context = await harness();
    const subject = enforcer(context);
    const get = vi.spyOn(context.registry, "get").mockImplementation(() => { throw new Error("starting"); });
    vi.spyOn(context.store, "append").mockResolvedValue(undefined);
    vi.useFakeTimers();
    try {
      await subject.start();
      await registerBudget(subject, context.registry.worker, declaration("wall-clock-ms", 6_000));
      get.mockRestore();
      context.advance(5_000);
      await vi.advanceTimersByTimeAsync(5_000);
      context.advance(1_000);
      await vi.advanceTimersByTimeAsync(1_000);
      expect(context.registry.stop).toHaveBeenCalledOnce();
    } finally { subject.close(); }
  });

  it("skips a pending warning if recovery happens after the hard deadline", async () => {
    const context = await harness();
    const enqueueBroker = vi.fn(async () => undefined);
    await registerBudget(enforcer(context), context.registry.worker);
    context.advance(800);
    await context.coordination.checkWallClockDeadline(WORKER_ID);
    context.advance(500);
    const coordination = await context.restartCoordination();
    const subject = enforcer({ ...context, coordination, enqueueBroker });
    try {
      await subject.start();
      expect(enqueueBroker).not.toHaveBeenCalled();
      expect(context.registry.stop).toHaveBeenCalledOnce();
      expect(coordination.getBudget(WORKER_ID)?.enforcement.state).toBe("hard-stop-requested");
    } finally { subject.close(); }
  });

  it("coalesces periodic checks and observation callbacks into one check per interval", async () => {
    const context = await harness();
    const subject = enforcer(context);
    await registerBudget(subject, context.registry.worker, declaration("tokens", 1_000_000));
    context.registry.observation.tokenCount = 100;
    // Preserve real service notifications while making the timer test independent of disk latency.
    vi.spyOn(context.store, "append").mockResolvedValue(undefined);
    const observe = vi.spyOn(context.coordination, "observeBudget");
    vi.useFakeTimers();
    try {
      await subject.start();
      expect(observe).toHaveBeenCalledTimes(1);
      for (let tick = 1; tick <= 4; tick++) {
        context.advance(5_000);
        await vi.advanceTimersByTimeAsync(5_000);
        expect(observe).toHaveBeenCalledTimes(tick + 1);
      }
    } finally { subject.close(); }
  });

  it("does not pile up scheduled checks while provider telemetry is slow", async () => {
    const context = await harness();
    let release: (() => void) | undefined;
    let slow = false;
    const telemetry = vi.fn(async () => {
      if (slow) await new Promise<void>((resolve) => { release = resolve; });
      return {};
    });
    const subject = enforcer({ ...context, telemetry });
    await registerBudget(subject, context.registry.worker, declaration("tokens", 1_000_000));
    vi.spyOn(context.store, "append").mockResolvedValue(undefined);
    vi.useFakeTimers();
    try {
      await subject.start();
      slow = true;
      for (let tick = 0; tick < 4; tick++) {
        context.advance(5_000);
        await vi.advanceTimersByTimeAsync(5_000);
      }
      expect(telemetry).toHaveBeenCalledTimes(2);
      subject.close();
      release?.();
      // Wait for the in-flight refresh before teardown.
      slow = false;
      await subject.refresh(WORKER_ID);
    } finally { subject.close(); release?.(); }
  });

  it("registers budget durably and captures issued lease credential", async () => {
    const context = await harness();
    const credentialSet = vi.fn();
    const subject = enforcer({ ...context, credentialSet });

    await registerBudget(subject, context.registry.worker);

    expect(context.coordination.getBudget(WORKER_ID)).toMatchObject({
      revision: 1,
      declaration: {
        resource: "session",
        allocation: { unit: "wall-clock-ms", amount: 1_000 },
      },
    });
    expect(credentialSet).toHaveBeenCalledWith(
      controller.controllerId,
      WORKER_ID,
      { leaseToken: expect.any(String), leaseVersion: 1 },
    );
    const transactions = (await readFile(context.store.path, "utf8")).trim().split("\n");
    expect(transactions).toHaveLength(1);
    expect(JSON.parse(transactions[0]!)).toMatchObject({
      subjects: [{ subjectId: WORKER_ID, budget: { revision: 1 } }],
      receipts: [{ mutationId: `worker-budget:register:${WORKER_ID}` }],
    });
    const restarted = await context.restartCoordination();
    expect(restarted.getBudget(WORKER_ID)).toEqual(context.coordination.getBudget(WORKER_ID));
  });

  it("persists soft threshold before enqueueing broker wrap-up nudge", async () => {
    const context = await harness();
    const statesAtEnqueue: string[] = [];
    const enqueueBroker = vi.fn(async (_input: BrokerInstructionInput) => {
      statesAtEnqueue.push(context.coordination.getBudget(WORKER_ID)?.enforcement.state ?? "missing");
    });
    const subject = enforcer({ ...context, enqueueBroker });
    await registerBudget(subject, context.registry.worker);
    context.advance(800);

    await subject.refresh(WORKER_ID);

    expect(enqueueBroker).toHaveBeenCalledTimes(1);
    expect(statesAtEnqueue).toEqual(["soft-pending"]);
    expect(enqueueBroker).toHaveBeenCalledWith({
      actorSessionId: PARENT_ID,
      targetSessionId: WORKER_ID,
      message: expect.stringContaining("Wrap up current work now"),
      messageId: expect.stringMatching(/^[0-9a-f-]{36}$/u),
    });
    expect(context.coordination.getBudget(WORKER_ID)).toMatchObject({
      measurement: { status: "known", amount: 800, source: "wall-clock" },
      enforcement: { state: "soft-notified", revision: 1 },
    });

    await subject.refresh(WORKER_ID);
    expect(enqueueBroker).toHaveBeenCalledTimes(1);
  });

  it("blocks consumption at hard threshold before existing registry stop executes", async () => {
    const context = await harness();
    let subject: WorkerBudgetEnforcer;
    context.registry.stop.mockImplementation(async () => {
      expect(context.coordination.getBudget(WORKER_ID)?.enforcement.state).toBe("hard-reached");
      expect(() => subject.assertMayConsume(WORKER_ID)).toThrow(expect.objectContaining({
        code: "WORKER_BUDGET_EXHAUSTED",
      }));
    });
    subject = enforcer(context);
    await registerBudget(subject, context.registry.worker);
    context.advance(1_000);

    await subject.refresh(WORKER_ID);

    expect(context.registry.stop).toHaveBeenCalledWith(WORKER_ID);
    expect(context.coordination.getBudget(WORKER_ID)).toMatchObject({
      measurement: { status: "known", amount: 1_000 },
      enforcement: { state: "hard-stop-requested", revision: 1 },
    });
    expect(() => subject.assertMayConsume(WORKER_ID)).toThrow(expect.objectContaining({
      code: "WORKER_BUDGET_EXHAUSTED",
    }));
  });

  it("recovers durable soft-pending state and retries same deterministic nudge", async () => {
    const context = await harness();
    const failedMessages: string[] = [];
    const failingQueue = vi.fn(async (input: { messageId?: string }) => {
      failedMessages.push(input.messageId ?? "");
      throw new Error("instruction transport unavailable");
    });
    const first = enforcer({ ...context, enqueueBroker: failingQueue as never });
    await registerBudget(first, context.registry.worker);
    context.advance(800);

    await expect(first.refresh(WORKER_ID)).rejects.toThrow("instruction transport unavailable");
    expect(context.coordination.getBudget(WORKER_ID)?.enforcement.state).toBe("soft-pending");

    const restartedCoordination = await context.restartCoordination();
    const recoveredMessages: string[] = [];
    const recoveredQueue = vi.fn(async (input: { messageId?: string }) => {
      recoveredMessages.push(input.messageId ?? "");
    });
    const recovered = enforcer({
      ...context,
      coordination: restartedCoordination,
      enqueueBroker: recoveredQueue as never,
    });
    await recovered.start();
    recovered.close();

    expect(recoveredQueue).toHaveBeenCalledTimes(1);
    expect(new Set(recoveredMessages)).toEqual(new Set(failedMessages));
    expect(restartedCoordination.getBudget(WORKER_ID)?.enforcement.state).toBe("soft-notified");
  });

  it("recovers durable hard-reached state and retries existing stop path", async () => {
    const context = await harness();
    context.registry.stop.mockRejectedValueOnce(new Error("stop transport unavailable"));
    const first = enforcer(context);
    await registerBudget(first, context.registry.worker);
    context.advance(1_000);

    await expect(first.refresh(WORKER_ID)).rejects.toThrow("stop transport unavailable");
    expect(context.coordination.getBudget(WORKER_ID)?.enforcement.state).toBe("hard-reached");
    expect(() => first.assertMayConsume(WORKER_ID)).toThrow(expect.objectContaining({
      code: "WORKER_BUDGET_EXHAUSTED",
    }));

    const restartedCoordination = await context.restartCoordination();
    const recoveredRegistry = new FakeRegistry(context.registry.worker);
    const recovered = enforcer({
      ...context,
      registry: recoveredRegistry,
      coordination: restartedCoordination,
    });
    await recovered.start();
    recovered.close();

    expect(recoveredRegistry.stop).toHaveBeenCalledOnce();
    expect(recoveredRegistry.stop).toHaveBeenCalledWith(WORKER_ID);
    expect(restartedCoordination.getBudget(WORKER_ID)?.enforcement.state).toBe(
      "hard-stop-requested",
    );
  });

  it("derives percent consumption from provider remaining delta and preserves missing telemetry as unknown", async () => {
    const context = await harness();
    const snapshots: ParsedProviderBudgetTelemetry[] = [
      {
        providerUsage: {
          window: "weekly",
          usedPercent: 30,
          remainingPercent: 70,
          observedAt: new Date(BASE_MS).toISOString(),
        },
      },
      {
        providerUsage: {
          window: "weekly",
          usedPercent: 34,
          remainingPercent: 66,
          observedAt: new Date(BASE_MS + 1_000).toISOString(),
        },
      },
    ];
    const telemetry = vi.fn(async () => snapshots.shift() ?? {});
    const subject = enforcer({ ...context, telemetry });
    await registerBudget(subject, context.registry.worker, declaration("percent", 20));

    await subject.refresh(WORKER_ID);
    expect(context.coordination.getBudget(WORKER_ID)).toMatchObject({
      measurement: { status: "known", unit: "percent", amount: 0, quality: "approximate" },
      providerRemaining: { status: "available", unit: "percent", amount: 70 },
    });
    context.advance(1_000);
    await subject.refresh(WORKER_ID);
    expect(context.coordination.getBudget(WORKER_ID)).toMatchObject({
      measurement: { status: "known", unit: "percent", amount: 4, quality: "approximate" },
      providerRemaining: { status: "available", unit: "percent", amount: 66 },
      enforcement: { state: "active" },
    });

    const missingContext = await harness();
    const missing = enforcer(missingContext);
    await registerBudget(missing, missingContext.registry.worker, declaration("percent", 20));
    await missing.refresh(WORKER_ID);
    expect(missingContext.coordination.getBudget(WORKER_ID)).toMatchObject({
      measurement: { status: "unknown" },
      providerRemaining: { status: "unavailable" },
      enforcement: { state: "active" },
    });
  });

  // A resumed provider's token counter restarts at zero. Tokens the earlier generation consumed
  // must stay counted, or a worker could reset its way under a hard cap it had already spent.
  it("accumulates token consumption across process generations", async () => {
    const context = await harness();
    const enqueueBroker = vi.fn(async (_input: BrokerInstructionInput) => undefined);
    const subject = enforcer({ ...context, enqueueBroker });
    await registerBudget(subject, context.registry.worker, declaration("tokens", 1_000));

    context.registry.observation = { generation: 1, canonicalTurns: 0, tokenCount: 700 };
    await subject.refresh(WORKER_ID);
    expect(context.coordination.getBudget(WORKER_ID)).toMatchObject({
      measurement: {
        status: "known",
        unit: "tokens",
        amount: 700,
        source: "terminal-token-counter",
        generation: 1,
        generationBaseline: 0,
      },
      enforcement: { state: "active" },
    });

    // Resume: generation 2's counter starts over, on top of the 700 generation 1 spent.
    context.registry.observation = { generation: 2, canonicalTurns: 0, tokenCount: 50 };
    await subject.refresh(WORKER_ID);
    expect(context.coordination.getBudget(WORKER_ID)).toMatchObject({
      measurement: { status: "known", amount: 750, generation: 2, generationBaseline: 700 },
      enforcement: { state: "active" },
    });

    // The baseline holds within the generation: the counter adds onto 700, it does not restack.
    context.registry.observation = { generation: 2, canonicalTurns: 0, tokenCount: 150 };
    await subject.refresh(WORKER_ID);
    expect(context.coordination.getBudget(WORKER_ID)).toMatchObject({
      measurement: { status: "known", amount: 850, generation: 2, generationBaseline: 700 },
      enforcement: { state: "soft-notified" },
    });
    expect(enqueueBroker).toHaveBeenCalledTimes(1);

    context.registry.observation = { generation: 2, canonicalTurns: 0, tokenCount: 300 };
    await subject.refresh(WORKER_ID);
    expect(context.registry.stop).toHaveBeenCalledWith(WORKER_ID);
    expect(context.coordination.getBudget(WORKER_ID)).toMatchObject({
      measurement: { status: "known", amount: 1_000, generation: 2, generationBaseline: 700 },
      enforcement: { state: "hard-stop-requested" },
    });
  });
});
