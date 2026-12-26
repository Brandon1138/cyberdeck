import { describe, expect, it, vi } from "vitest";
import {
  AgentControlService,
  AgentStartWorkerParamsSchema,
  AgentStartWorkersParamsSchema,
  AgentWaitWorkersParamsSchema,
} from "../../src/orchestration/agent-control-service.js";
import {
  orchestratorController,
  type OrchestratorBinding,
} from "../../src/domain/orchestrator.js";
import type { BrokerEvent } from "../../src/domain/events.js";
import type { SessionRecord } from "../../src/domain/session.js";
import { renderScoutDecisionCard } from "../../src/domain/scout-output.js";
import { isFableModel } from "../../src/domain/policy.js";
import {
  WORKER_PROVIDER_CAPABILITIES,
  workerProviderCapability,
} from "../../src/orchestration/worker-capabilities.js";
import { CodexProviderAdapter } from "../../src/providers/codex.js";

const ACTOR = "11111111-1111-4111-8111-111111111111";
const WORKER = "22222222-2222-4222-8222-222222222222";
const now = "2026-07-22T12:00:00.000Z";
const worker: SessionRecord = {
  id: WORKER,
  provider: "codex",
  cwd: "/repo/one",
  detached: true,
  sandbox: "read-only",
  createdAt: now,
  updatedAt: now,
  executionState: "active",
  attachmentState: "detached",
  pid: 12,
  exitCode: null,
  childIds: [],
};
const binding: OrchestratorBinding = {
  key: "workspace:/repo/one",
  kind: "primary",
  sessionId: ACTOR,
  provider: "codex",
  cwd: "/repo/one",
  sandbox: "read-only",
  scope: { kind: "workspace", cwd: "/repo/one" },
  grant: {
    subjectSessionId: ACTOR,
    capabilities: ["thread.list", "thread.read", "worker.start"],
    scope: { kind: "workspace", cwd: "/repo/one" },
  },
  createdAt: now,
  updatedAt: now,
};

/** The same binding with one or more operator delegation grants added. */
function granted(...capabilities: readonly string[]): OrchestratorBinding {
  return {
    ...binding,
    grant: {
      ...binding.grant,
      capabilities: [
        ...binding.grant.capabilities,
        ...capabilities,
      ] as OrchestratorBinding["grant"]["capabilities"],
    },
  };
}

describe("AgentControlService", () => {
  it("does not acknowledge notifications when result collection arrives after the caller deadline", async () => {
    vi.useFakeTimers();
    try {
      let finish!: (value: unknown) => void;
      const acknowledgeByDedupeKey = vi.fn();
      const service = new AgentControlService(
        { get: () => worker, waitForWorkerResults: () => new Promise(resolve => { finish = resolve; }) } as never,
        { findBySessionId: async () => binding } as never, {} as never, undefined,
        { notifications: { acknowledgeByDedupeKey } },
      );
      const pending = expect(service.waitForWorkers({ actorSessionId: ACTOR, targets: [{ sessionId: WORKER }], timeoutSeconds: 1 }))
        .rejects.toMatchObject({ code: "CONTROL_PLANE_TIMEOUT" });
      await vi.advanceTimersByTimeAsync(1_250); await pending;
      finish({ timedOut: false, results: [{ sessionId: WORKER, status: "completed", completedTurns: 1 }] });
      await vi.advanceTimersByTimeAsync(0);
      expect(acknowledgeByDedupeKey).not.toHaveBeenCalled();
    } finally { vi.useRealTimers(); }
  });
  it("counts binding lookup against the wait budget and never begins collection after a timed-out lookup", async () => {
    vi.useFakeTimers();
    try {
      let resolveBinding!: (value: OrchestratorBinding) => void;
      const waitForWorkerResults = vi.fn(async () => ({ timedOut: true, results: [] }));
      const service = new AgentControlService(
        { get: () => worker, waitForWorkerResults } as never,
        { findBySessionId: () => new Promise(resolve => { resolveBinding = resolve; }) } as never,
        {} as never,
      );
      const result = expect(service.waitForWorkers({ actorSessionId: ACTOR, targets: [{ sessionId: WORKER }], timeoutSeconds: 1 }))
        .rejects.toMatchObject({ code: "CONTROL_PLANE_TIMEOUT", message: expect.stringContaining("binding lookup") });
      await vi.advanceTimersByTimeAsync(1_000);
      await result;
      resolveBinding(binding);
      await vi.advanceTimersByTimeAsync(1);
      expect(waitForWorkerResults).not.toHaveBeenCalled();
    } finally { vi.useRealTimers(); }
  });

  it("subtracts completed admission time from the collection segment", async () => {
    let clock = Date.parse(now);
    const waitForWorkerResults = vi.fn(async () => ({ timedOut: true, results: [] }));
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults } as never,
      { findBySessionId: async () => { clock += 800; return binding; } } as never,
      {} as never, undefined, { now: () => clock },
    );
    await service.waitForWorkers({ actorSessionId: ACTOR, targets: [{ sessionId: WORKER }], timeoutSeconds: 1 });
    expect(waitForWorkerResults).toHaveBeenCalledWith([{ sessionId: WORKER, completionTarget: 1 }], 200, 1200);
  });
  it("cannot request child-environment grants through worker-start input", () => {
    const parsed = AgentStartWorkerParamsSchema.parse({
      actorSessionId: ACTOR,
      provider: "codex",
      cwd: "/repo/one",
      prompt: "Inspect repository",
      sshAuthSock: ["synthetic", "grant"].join("-"),
      environment: { SSH_AUTH_SOCK: ["synthetic", "grant"].join("-") },
    });

    expect(parsed).not.toHaveProperty("sshAuthSock");
    expect(parsed).not.toHaveProperty("environment");
  });

  it("accepts a standard worker budget and applies declaration defaults", () => {
    expect(AgentStartWorkerParamsSchema.parse({
      actorSessionId: ACTOR,
      provider: "codex",
      cwd: "/repo/one",
      prompt: "Inspect repository",
      budget: {
        resource: "weekly",
        allocation: { unit: "percent", amount: 20 },
      },
    })).toMatchObject({
      budget: {
        schemaVersion: 1,
        resource: "weekly",
        allocation: { unit: "percent", amount: 20 },
        policy: {
          softLimitRatio: 0.8,
          hardLimitRatio: 1,
          softAction: "wrap-up",
          hardAction: "stop",
        },
      },
    });
  });

  it("rejects a top-level scoped budget on strict Scout input", () => {
    expect(AgentStartWorkerParamsSchema.safeParse({
      actorSessionId: ACTOR,
      profile: "scout",
      cwd: "/repo/one",
      brief: {
        objective: "Inspect",
        scope: ["src/**"],
        questions: ["Where is launch policy?"],
        stopCondition: "Answer",
      },
      budget: {
        resource: "weekly",
        allocation: { unit: "percent", amount: 20 },
      },
    }).success).toBe(false);
  });

  it("refuses a budgeted worker before launch when budget storage is unavailable", async () => {
    const start = vi.fn();
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      cwd: "/repo/one",
      prompt: "Inspect repository",
      budget: {
        resource: "weekly",
        allocation: { unit: "percent", amount: 20 },
      },
    })).rejects.toMatchObject({ code: "WORKER_BUDGET_UNAVAILABLE" });
    expect(start).not.toHaveBeenCalled();
  });

  it.each(["gemini-4-neon-high", "claude-opus-5-5-high"])(
    "admits an interactive editing worker through the ordinary control path for %s", async model => {
      const start = vi.fn(async request => ({ ...worker, ...request, id: WORKER }));
      const service = new AgentControlService(
        { start } as never,
        { findBySessionId: vi.fn(async () => binding) } as never,
        {} as never,
      );
      const selection = {
        cwd: "/repo/one", provider: "antigravity", model, effort: "high",
        approvalMode: "prompt", sandbox: "workspace-write",
      } as const;
      await service.startWorker({ ...selection, actorSessionId: ACTOR, prompt: "Edit one fixture" });
      expect(start).toHaveBeenCalledOnce();
      expect(start.mock.calls[0]![0]).toMatchObject({ ...selection, kind: "worker" });
    });

  it("registers an unbudgeted worker with its launcher before provider startup", async () => {
    const register = vi.fn(async () => undefined);
    const start = vi.fn(async (request, _prompt, activate) => {
      const record = { ...worker, ...request, id: WORKER };
      await activate(record);
      expect(register).toHaveBeenCalledWith({
        record, name: "launch-test", controller: orchestratorController(binding),
      });
      return record;
    });
    const service = new AgentControlService({ start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never, {} as never, undefined,
      { workerBudgets: { register } });
    await service.startWorker({ actorSessionId: ACTOR, provider: "codex", cwd: "/repo/one", name: "launch-test", prompt: "test" });
    expect(start).toHaveBeenCalledOnce();
  });

  it("registers a budget with the durable worker record before activation completes", async () => {
    const register = vi.fn(async () => undefined);
    const start = vi.fn(async (request, _prompt, activate) => {
      const started = { ...worker, ...request, id: WORKER } as SessionRecord;
      await activate?.(started);
      return started;
    });
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      undefined,
      { workerBudgets: { register } },
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      cwd: "/repo/one",
      prompt: "Inspect repository",
      name: "budgeted-inspection",
      budget: {
        resource: "weekly",
        allocation: { unit: "percent", amount: 20 },
      },
    })).resolves.toMatchObject({ sessionId: WORKER });
    expect(start.mock.calls[0]).toHaveLength(5);
    expect(start.mock.calls[0]?.[0]).not.toHaveProperty("budget");
    expect(register).toHaveBeenCalledWith({
      record: expect.objectContaining({ id: WORKER, parentSessionId: ACTOR }),
      name: "budgeted-inspection",
      declaration: {
        schemaVersion: 1,
        resource: "weekly",
        allocation: { unit: "percent", amount: 20 },
        policy: {
          softLimitRatio: 0.8,
          hardLimitRatio: 1,
          softAction: "wrap-up",
          hardAction: "stop",
        },
      },
      controller: orchestratorController(binding),
    });
  });

  it("marks a registered budget failed when later worker initialization fails", async () => {
    const register = vi.fn(async () => undefined);
    const markLaunchFailed = vi.fn(async () => undefined);
    const start = vi.fn(async (request, _prompt, activate) => {
      const started = { ...worker, ...request, id: WORKER } as SessionRecord;
      await activate?.(started);
      throw new Error("provider initialization failed");
    });
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      undefined,
      { workerBudgets: { register, markLaunchFailed } },
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      cwd: "/repo/one",
      prompt: "Inspect repository",
      budget: {
        resource: "session",
        allocation: { unit: "tokens", amount: 10_000 },
      },
    })).rejects.toThrow("provider initialization failed");
    expect(markLaunchFailed).toHaveBeenCalledWith({
      workerId: WORKER,
      reason: "provider initialization failed",
    });
  });

  it("accepts 64-worker start and wait batches from one orchestrator turn", () => {
    const workers = Array.from({ length: 64 }, (_, index) => ({
      provider: "codex" as const,
      cwd: "/repo/one",
      prompt: `Worker ${index}`,
    }));
    const targets = Array.from({ length: 64 }, () => ({
      sessionId: crypto.randomUUID(),
      completionTarget: 1,
    }));

    expect(AgentStartWorkersParamsSchema.parse({ actorSessionId: ACTOR, workers }).workers).toHaveLength(64);
    expect(AgentWaitWorkersParamsSchema.parse({ actorSessionId: ACTOR, targets }).targets).toHaveLength(64);
  });

  it("lists and reads only threads inside the bound workspace", async () => {
    const outside = { ...worker, id: crypto.randomUUID(), cwd: "/repo/two" };
    const service = new AgentControlService(
      { list: () => [worker, outside], get: () => worker } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn(async () => ({ events: [], nextCursor: 0 })) } as never,
    );

    await expect(service.listThreads({ actorSessionId: ACTOR, view: "full" })).resolves.toMatchObject({
      view: "full",
      threads: [worker],
      total: 1,
      returned: 1,
    });
    await expect(service.readThread(ACTOR, WORKER)).resolves.toEqual({ events: [], nextCursor: 0 });
  });

  it("reads Scout artifacts through monotonic byte cursors under thread.read authority", async () => {
    const readScoutArtifact = vi.fn(async (
      _sessionId: string,
      artifact: "card" | "evidence" | "trace",
      afterByte: number,
    ) => ({
      artifact,
      text: "chunk",
      afterByte,
      nextByte: 5,
      totalBytes: 5,
      complete: true,
    }));
    const service = new AgentControlService(
      { get: () => worker, readScoutArtifact } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    await expect(service.readScoutArtifact({
      actorSessionId: ACTOR,
      sessionId: WORKER,
      artifact: "card",
      afterByte: 0,
    })).resolves.toMatchObject({
      text: "chunk",
      nextByte: 5,
      handle: `scout://${WORKER}/card`,
    });
    await expect(service.readScoutArtifact({
      actorSessionId: ACTOR,
      sessionId: WORKER,
      artifact: "card",
      afterByte: 0,
    })).rejects.toMatchObject({ code: "STALE_SCOUT_ARTIFACT_CURSOR" });
  });

  it("refuses a worker start outside the capability scope", async () => {
    const service = new AgentControlService(
      {} as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );
    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      cwd: "/repo/two",
      prompt: "Inspect",
    })).rejects.toMatchObject({ code: "CAPABILITY_DENIED" });
  });

  it("allows a fleet orchestrator to start workers across repositories", async () => {
    const fleetBinding: OrchestratorBinding = {
      ...binding,
      key: "fleet",
      scope: { kind: "fleet" },
      grant: { ...binding.grant, scope: { kind: "fleet" } },
    };
    const start = vi.fn(async (request) => ({
      ...worker,
      ...request,
      id: WORKER,
      name: request.name,
    }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => fleetBinding) } as never,
      {} as never,
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      effort: "low",
      cwd: "/repo/two",
      prompt: "Inspect the sibling repository",
    })).resolves.toMatchObject({ sessionId: WORKER });
    expect(start).toHaveBeenCalledWith(expect.objectContaining({ cwd: "/repo/two" }), expect.any(String), undefined, undefined, expect.any(Function));
  });

  it("starts an advertised worker with effort and returns only compact wait coordinates", async () => {
    const start = vi.fn(async (request) => ({
      ...worker,
      ...request,
      id: WORKER,
      name: request.name,
    }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      effort: "low",
      executor: "orbstack-container",
      executionProfile: "ordinary",
      cwd: "/repo/one",
      prompt: "Return 8 + 1000",
      name: "connectivity-sol",
    })).resolves.toEqual({
      sessionId: WORKER,
      name: "connectivity-sol",
      provider: "codex",
      model: "gpt-5.6-sol",
      effort: "low",
      completionTarget: 1,
    });
    expect(start).toHaveBeenCalledWith(expect.objectContaining({ effort: "low", executor: "orbstack-container", executionProfile: "ordinary" }), "Return 8 + 1000", undefined, undefined, expect.any(Function));
    expect(start.mock.calls[0]).toHaveLength(5);
  });

  it("tells an automatic Codex worker that its MCP calls will still stop at an approval prompt", async () => {
    // Silence here is what stalled the 2026-08-14 workers: automatic approval was granted, the
    // session dead-ended at an interactive MCP prompt, and nothing had said it would.
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    const result = await service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      approvalMode: "auto",
      cwd: "/repo/one",
      prompt: "Inspect",
    });
    expect(result.warnings?.join("\n")).toContain("MCP tool");
  });

  it("refuses Claude host read-only and preserves the independent guest boundary", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never, { findBySessionId: vi.fn(async () => binding) } as never, {} as never,
    );
    const request = { actorSessionId: ACTOR, provider: "claude", model: "opus", sandbox: "read-only",
      cwd: "/repo/one", prompt: "Inspect" } as const;
    for (const approvalMode of ["prompt", "auto"] as const) {
      await expect(service.startWorker({ ...request, approvalMode }))
        .rejects.toMatchObject({ code: "PROVIDER_SANDBOX_UNSUPPORTED", message: expect.stringContaining("read-only") });
    }
    expect(start).not.toHaveBeenCalled();
    await service.startWorker({ ...request, executor: "orbstack-container", approvalMode: "prompt" });
    expect(start).toHaveBeenCalledWith(
      expect.objectContaining({ sandbox: "read-only", approvalMode: "auto", executor: "orbstack-container" }),
      "Inspect", undefined, undefined, expect.any(Function));
  });

  it("launches ordinary Claude workers with Auto even with a legacy provider preference", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never, { findBySessionId: vi.fn(async () => binding) } as never, {} as never, undefined,
      { providerPermissions: { list: async () => ({ claude: "permissioned" as const }) } },
    );
    for (const approvalMode of [undefined, "prompt", "auto"] as const) {
      await service.startWorker({ actorSessionId: ACTOR, provider: "claude", model: "opus",
        cwd: "/repo/one", prompt: "Implement", approvalMode });
      expect(start).toHaveBeenLastCalledWith(
        expect.objectContaining({ sandbox: "workspace-write", approvalMode: "auto" }),
        "Implement", undefined, undefined, expect.any(Function));
    }
  });

  it("does not warn when the provider delivers everything the request asked for", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd: "/repo/one",
      prompt: "Inspect",
    })).resolves.not.toHaveProperty("warnings");
  });

  it("refuses a worker told to create a worktree it will not be allowed to create", async () => {
    const start = vi.fn();
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      undefined,
      {
        workspaceProbe: {
          gitCommonDirectory: async () => "/repo/one/.git/worktrees-store",
          worktreeRoot: async () => "/repo/one",
          checkedOutBranch: async () => "main",
          refResolves: async () => true,
          isBareRepository: async () => undefined,
          primaryWorktree: async () => undefined,
        },
      },
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd: "/repo/one",
      prompt: "Create a worktree and work in it",
      sandbox: "read-only",
      workspace: {
        worktreePath: "/repo/one/worktrees/mik-70",
        branch: "brandon/mik-70",
        baseRef: "main",
        provisioning: "worker-provisioned",
        writableRoots: [],
      },
    })).rejects.toMatchObject({ code: "WORKSPACE_PROVISIONING_REQUIRES_WRITE" });
    expect(start).not.toHaveBeenCalled();
  });

  it("grants a validated worker its declared writable roots at launch", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      undefined,
      {
        workspaceProbe: {
          gitCommonDirectory: async () => "/repo/one/.git",
          worktreeRoot: async () => "/repo/one",
          checkedOutBranch: async () => "main",
          refResolves: async () => true,
          isBareRepository: async () => undefined,
          primaryWorktree: async () => undefined,
        },
      },
    );

    const workspace = {
      worktreePath: "/repo/one",
      branch: "main",
      baseRef: "main",
      provisioning: "pre-provisioned" as const,
      writableRoots: ["/var/tmp/mik-70-reports"],
    };
    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd: "/repo/one",
      prompt: "Write a report",
      sandbox: "workspace-write",
      workspace,
    })).resolves.toMatchObject({ sessionId: WORKER });
    expect(start.mock.calls[0]?.[0]).toMatchObject({ workspace });
  });

  it("refuses a pre-provisioned workspace whose worktree nobody created", async () => {
    const service = new AgentControlService(
      { start: vi.fn() } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      undefined,
      {
        workspaceProbe: {
          gitCommonDirectory: async () => undefined,
          worktreeRoot: async () => undefined,
          checkedOutBranch: async () => undefined,
          refResolves: async () => false,
          isBareRepository: async () => undefined,
          primaryWorktree: async () => undefined,
        },
      },
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd: "/repo/one",
      prompt: "Work",
      sandbox: "workspace-write",
      workspace: {
        worktreePath: "/repo/one",
        branch: "brandon/mik-70",
        baseRef: "main",
        provisioning: "pre-provisioned",
        writableRoots: [],
      },
    })).rejects.toMatchObject({ code: "WORKSPACE_WORKTREE_MISSING" });
  });

  it("resolves Scout profile into fixed Tier 1 Composer state and structured prompt", async () => {
    const start = vi.fn(async (request) => ({
      ...worker,
      ...request,
      provider: "cursor",
      model: "composer",
      id: WORKER,
      effectiveState: {
        lifecycle: "worker",
        profile: "scout",
        tier: 1,
        provider: "cursor",
        model: "composer",
        permissions: "read-only",
        approvalMode: "auto",
        transport: "headless-stream-json",
        leasePolicy: request.leasePolicy,
      },
    }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      undefined,
      { scoutEgress: { allows: vi.fn(async () => true) } },
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      profile: "scout",
      cwd: "/repo/one",
      brief: {
        objective: "Locate launch validation",
        scope: ["src/providers/cursor/**"],
        questions: ["How is /run-everything verified?"],
        stopCondition: "Return source-backed answer",
        budget: { maxWallClockMs: 30_000, maxTokens: 4_000 },
      },
    })).resolves.toMatchObject({
      sessionId: WORKER,
      provider: "cursor",
      model: "composer",
      profile: "scout",
      effectiveState: {
        lifecycle: "worker",
        profile: "scout",
        tier: 1,
        permissions: "read-only",
        approvalMode: "auto",
        leasePolicy: "expire-and-discard",
      },
    });
    expect(start).toHaveBeenCalledWith(expect.objectContaining({
      provider: "cursor",
      model: "composer",
      sandbox: "read-only",
      approvalMode: "auto",
      kind: "worker",
      profile: "scout",
      leasePolicy: "expire-and-discard",
      workerMode: "normal",
    }), expect.stringContaining("CYBERDECK_SCOUT_CARD_BEGIN"), undefined, undefined, expect.any(Function));
  });

  it("rejects incomplete Scout briefs before launch", () => {
    expect(() => AgentStartWorkerParamsSchema.parse({
      actorSessionId: ACTOR,
      profile: "scout",
      cwd: "/repo/one",
      brief: {
        objective: "Inspect",
        scope: ["src/**"],
        questions: [],
        stopCondition: "Answer",
        budget: { maxWallClockMs: 30_000, maxTokens: 4_000 },
      },
    })).toThrow();
  });

  it("rejects provider overrides on fixed Scout profile", () => {
    expect(() => AgentStartWorkerParamsSchema.parse({
      actorSessionId: ACTOR,
      profile: "scout",
      provider: "claude",
      cwd: "/repo/one",
      brief: {
        objective: "Inspect",
        scope: ["src/**"],
        questions: ["Where is launch policy?"],
        stopCondition: "Answer",
        budget: { maxWallClockMs: 30_000, maxTokens: 4_000 },
      },
    })).toThrow();
  });

  it("rejects Scout-only fields on a standard worker instead of stripping them", () => {
    expect(() => AgentStartWorkerParamsSchema.parse({
      actorSessionId: ACTOR,
      provider: "cursor",
      model: "composer",
      cwd: "/repo/one",
      sandbox: "read-only",
      prompt: "Inspect",
      brief: {
        objective: "Inspect",
        scope: ["src/**"],
        questions: ["Where is launch policy?"],
        stopCondition: "Answer",
        budget: { maxWallClockMs: 30_000, maxTokens: 4_000 },
      },
      leasePolicy: "orphan-for-adoption",
    })).toThrow();
    expect(() => AgentStartWorkersParamsSchema.parse({
      actorSessionId: ACTOR,
      workers: [{
        provider: "cursor",
        cwd: "/repo/one",
        sandbox: "read-only",
        prompt: "Inspect",
        leasePolicy: "expire-and-discard",
      }],
    })).toThrow();
  });

  it("rejects Scout scope entries that escape cwd", async () => {
    const start = vi.fn();
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );
    await expect(service.startWorker({
      actorSessionId: ACTOR,
      profile: "scout",
      cwd: "/repo/one",
      brief: {
        objective: "Inspect sibling",
        scope: ["../two/**"],
        questions: ["What is there?"],
        stopCondition: "Answer",
        budget: { maxWallClockMs: 30_000, maxTokens: 4_000 },
      },
    })).rejects.toMatchObject({ code: "CAPABILITY_DENIED" });
    expect(start).not.toHaveBeenCalled();
  });

  it("fails Scout source egress closed without an exact operator grant", async () => {
    const start = vi.fn();
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      undefined,
      { scoutEgress: { allows: vi.fn(async () => false) } },
    );
    await expect(service.startWorker({
      actorSessionId: ACTOR,
      profile: "scout",
      cwd: "/repo/one",
      brief: {
        objective: "Inspect",
        scope: ["src/**"],
        questions: ["Where is launch policy?"],
        stopCondition: "Answer",
      },
    })).rejects.toMatchObject({
      code: "SCOUT_EGRESS_NOT_GRANTED",
      message: expect.stringContaining("cyberdeck scout-egress on --root '/repo/one'"),
    });
    expect(start).not.toHaveBeenCalled();
  });

  it("starts a dozen Scout profiles concurrently without pane interaction", async () => {
    let active = 0;
    let maximumActive = 0;
    const start = vi.fn(async (request) => {
      active += 1;
      maximumActive = Math.max(maximumActive, active);
      await new Promise((resolve) => setTimeout(resolve, 5));
      active -= 1;
      return {
        ...worker,
        ...request,
        id: crypto.randomUUID(),
        provider: "cursor",
        model: "composer",
      };
    });
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      undefined,
      { scoutEgress: { allows: vi.fn(async () => true) } },
    );
    const results = await service.startWorkers({
      actorSessionId: ACTOR,
      workers: Array.from({ length: 12 }, (_, index) => ({
        profile: "scout" as const,
        cwd: "/repo/one",
        name: `scout-${index}`,
        brief: {
          objective: `Probe ${index}`,
          scope: ["src/**"],
          questions: [`Question ${index}`],
          stopCondition: "Return report",
          budget: { maxWallClockMs: 30_000, maxTokens: 4_000 },
        },
      })),
    });

    expect(results).toHaveLength(12);
    expect(results.every((result) => result.ok === true)).toBe(true);
    expect(maximumActive).toBe(12);
  });

  it("forwards an explicit auto approval request without changing the omitted default", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    await service.startWorker({
      actorSessionId: ACTOR,
      provider: "claude",
      model: "opus",
      cwd: "/repo/one",
      approvalMode: "auto",
      prompt: "Implement the focused fix",
    });
    expect(start).toHaveBeenLastCalledWith(expect.objectContaining({ approvalMode: "auto" }), expect.any(String), undefined, undefined, expect.any(Function));

    await service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd: "/repo/one",
      prompt: "Review the fix",
    });
    expect(start.mock.calls.at(-1)?.[0]).not.toHaveProperty("approvalMode");
  });

  it("composes an MCP-requested auto Codex worker into -a never", async () => {
    let launchArgs: string[] = [];
    const start = vi.fn(async (request) => {
      const session = { ...worker, ...request, id: WORKER, provider: "codex" as const };
      launchArgs = new CodexProviderAdapter().buildLaunchSpec(session).args;
      return session;
    });
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    await service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd: "/repo/one",
      sandbox: "workspace-write",
      approvalMode: "auto",
      prompt: "Land the focused fix",
    });

    expect(launchArgs).toEqual(expect.arrayContaining(["-a", "never"]));
    expect(launchArgs).not.toContain("on-request");
    expect(launchArgs).toEqual(expect.arrayContaining(["-s", "workspace-write"]));
  });

  it("requires Run Everything for standard managed Cursor workers", async () => {
    const start = vi.fn(async (request) => ({
      ...worker,
      ...request,
      provider: "cursor",
      id: WORKER,
    }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      undefined,
      {
        providerPermissions: {
          list: vi.fn(async () => ({ cursor: "automatic" as const })),
          set: vi.fn(),
        },
      },
    );

    await service.startWorker({
      actorSessionId: ACTOR,
      provider: "cursor",
      model: "composer-2.5",
      cwd: "/repo/one",
      prompt: "Open the pull request",
    });

    expect(start).toHaveBeenCalledWith(expect.objectContaining({
      provider: "cursor",
      approvalMode: "auto",
      sandbox: "workspace-write",
    }), "Open the pull request", undefined, undefined, expect.any(Function));
    for (const incompatible of [{ approvalMode: "prompt" }, { sandbox: "read-only" }] as const) {
      await expect(service.startWorker({
        actorSessionId: ACTOR, provider: "cursor", cwd: "/repo/one", prompt: "inspect", ...incompatible,
      })).rejects.toMatchObject({ code: "PROVIDER_APPROVAL_MODE_UNSUPPORTED" });
    }
    expect(start).toHaveBeenCalledOnce();
  });

  it("snapshots an enabled Caveman preference into newly started workers", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      { get: vi.fn(async () => ({ caveman: true })) } as never,
    );

    await service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd: "/repo/one",
      prompt: "Inspect",
    });

    expect(start).toHaveBeenCalledWith(expect.objectContaining({
      kind: "worker",
      workerMode: "caveman",
    }), "Inspect", undefined, undefined, expect.any(Function));
  });

  it("lets a per-spawn workerMode opt an orchestrator spawn out of an enabled Caveman preference (MIK-79)", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
      { get: vi.fn(async () => ({ caveman: true })) } as never,
    );

    await service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-5.6-sol",
      cwd: "/repo/one",
      prompt: "Inspect",
      workerMode: "normal",
    });

    expect(start).toHaveBeenCalledWith(expect.objectContaining({
      kind: "worker",
      workerMode: "normal",
    }), "Inspect", undefined, undefined, expect.any(Function));
  });

  it("denies Fable workers until the operator grant is enabled", async () => {
    const start = vi.fn();
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "claude",
      model: "fable",
      effort: "high",
      cwd: "/repo/one",
      prompt: "Review the architecture",
    })).rejects.toMatchObject({
      code: "CAPABILITY_DENIED",
      message: expect.stringContaining("/fable-workers on"),
    });
    expect(start).not.toHaveBeenCalled();
  });

  it("allows an explicitly selected Fable worker after the operator grant is enabled", async () => {
    const enabled: OrchestratorBinding = {
      ...binding,
      grant: {
        ...binding.grant,
        capabilities: [...binding.grant.capabilities, "worker.start.fable"],
      },
    };
    const start = vi.fn(async (request) => ({
      ...worker,
      ...request,
      provider: "claude",
      id: WORKER,
      name: request.name,
    }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => enabled) } as never,
      {} as never,
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "claude",
      model: "fable",
      effort: "high",
      cwd: "/repo/one",
      prompt: "Review the architecture",
    })).resolves.toMatchObject({ provider: "claude", model: "fable" });
    expect(start).toHaveBeenCalledWith(expect.objectContaining({
      parentSessionId: ACTOR,
      model: "fable",
    }), "Review the architecture", undefined, undefined, expect.any(Function));
  });

  // MIK-96: the binding here is the one `ensure` writes for a brand-new orchestrator — no operator
  // toggle has ever been run against it — and Cursor has to be dispatchable from exactly that.
  it("starts a Cursor worker for a fresh binding with no operator toggle", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "cursor",
      model: "composer-2.5",
      cwd: "/repo/one",
      prompt: "Open the pull request",
    })).resolves.toMatchObject({ provider: "cursor" });
    expect(start).toHaveBeenCalled();
  });

  /**
   * The catalog is the contract: what it advertises to an orchestrator is what dispatch must accept.
   * Every Cursor slug it lists launches from a fresh binding, and the one exception — a Fable slug —
   * is the one its own notes name, so the two surfaces cannot disagree about Cursor.
   */
  it("dispatches every advertised Cursor model a fresh binding is offered", async () => {
    const catalog = workerProviderCapability("cursor", WORKER_PROVIDER_CAPABILITIES)!;
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    for (const model of catalog.models) {
      const attempt = service.startWorker({
        actorSessionId: ACTOR,
        provider: "cursor",
        model,
        cwd: "/repo/one",
        prompt: "Open the pull request",
      });
      if (isFableModel(model)) {
        await expect(attempt).rejects.toMatchObject({
          code: "CAPABILITY_DENIED",
          message: expect.stringContaining("/fable-workers on"),
        });
        continue;
      }
      await expect(attempt).resolves.toMatchObject({ provider: "cursor", model });
    }
    expect(catalog.notes.some((note) => note.includes("worker.start.fable"))).toBe(true);
    expect(catalog.notes.some((note) => note.includes("worker.start.cursor"))).toBe(false);
  });

  it.each(["claude-fable-5", "vendor:fable.5"])("enforces the advertised Fable grant on Grok Build (%s)", async model => {
    const start = vi.fn();
    const actor = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );
    expect(workerProviderCapability("grok")?.notes.join(" ")).toContain("worker.start.fable");
    await expect(actor.startWorker({
      actorSessionId: ACTOR, provider: "grok", model, cwd: "/repo/one", prompt: "Review the architecture",
    })).rejects.toMatchObject({ code: "CAPABILITY_DENIED", message: expect.stringContaining("/fable-workers on") });
    expect(start).not.toHaveBeenCalled();
  });

  it("gates a Cursor Fable slug on worker.start.fable and nothing else", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: WORKER }));
    const ungranted = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );
    const fableGranted = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => granted("worker.start.fable")) } as never,
      {} as never,
    );
    const fableWorker = {
      actorSessionId: ACTOR,
      provider: "cursor" as const,
      model: "claude-fable-5-high",
      cwd: "/repo/one",
      prompt: "Review the architecture",
    };

    await expect(ungranted.startWorker(fableWorker)).rejects.toMatchObject({
      code: "CAPABILITY_DENIED",
      message: expect.stringContaining("/fable-workers on"),
    });
    await expect(fableGranted.startWorker(fableWorker)).resolves.toMatchObject({ provider: "cursor" });
  });

  it("rejects guessed Codex aliases and unsupported effort before launch", async () => {
    const start = vi.fn();
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );
    const permitted = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    await expect(service.startWorker({
      actorSessionId: ACTOR,
      provider: "codex",
      model: "sol",
      cwd: "/repo/one",
      prompt: "Ping",
    })).rejects.toMatchObject({
      code: "MODEL_ID_NOT_CANONICAL",
      message: expect.stringContaining("gpt-5.6-sol"),
    });
    await expect(permitted.startWorker({
      actorSessionId: ACTOR,
      provider: "cursor",
      model: "composer-2.5",
      effort: "low",
      cwd: "/repo/one",
      prompt: "Ping",
    })).rejects.toMatchObject({ code: "EFFORT_NOT_SUPPORTED" });
    expect(start).not.toHaveBeenCalled();
  });

  it("prevents an orchestrator from rereading a transcript behind its durable cursor", async () => {
    const read = vi.fn(async (_sessionId: string, afterCursor: number) => ({
      events: [],
      nextCursor: afterCursor === 0 ? 12 : afterCursor,
    }));
    const service = new AgentControlService(
      { get: () => worker } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read } as never,
    );

    await expect(service.readThread(ACTOR, WORKER, 0)).resolves.toMatchObject({ nextCursor: 12 });
    await expect(service.readThread(ACTOR, WORKER, 0)).rejects.toMatchObject({
      code: "STALE_THREAD_CURSOR",
      message: expect.stringContaining("cursor 12"),
    });
    expect(read).toHaveBeenCalledOnce();
  });

  it("retries a lost final detail fragment until the caller acknowledges its event cursor", async () => {
    const event = { id: WORKER, sessionId: WORKER, cursor: 1, occurredAt: now, kind: "turn" as const,
      source: "provider" as const, text: "large result".repeat(3000), data: {} };
    let authorized = true;
    const service = new AgentControlService(
      { get: () => worker } as never,
      { findBySessionId: async () => authorized ? binding : undefined } as never,
      { read: async (_session: string, after: number) => ({ events: after < 1 ? [event] : [], nextCursor: Math.max(1, after) }) } as never,
    );
    let continuation, lastOptions = {};
    let page;
    do {
      lastOptions = { maxBytes: 1024, ...(continuation === undefined ? {} : { continuation }) };
      page = await service.readThread(ACTOR, WORKER, 0, 1, lastOptions);
      continuation = page.continuation;
    } while (continuation !== undefined);
    expect(page.nextCursor).toBe(1);
    expect(await service.readThread(ACTOR, WORKER, 0, 1, lastOptions)).toEqual(page);
    authorized = false;
    await expect(service.readThread(ACTOR, WORKER, 0, 1, lastOptions)).rejects.toMatchObject({ code: "ACTOR_NOT_AUTHORIZED" });
    authorized = true;
    await service.readThread(ACTOR, WORKER, 1, 1);
    await expect(service.readThread(ACTOR, WORKER, 0, 1, lastOptions)).rejects.toMatchObject({ code: "STALE_THREAD_CURSOR" });
  });

  it("waits for several worker results through the broker instead of reading transcripts", async () => {
    const waitForWorkerResults = vi.fn(async () => ({ timedOut: false, results: [] }));
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined, { now: () => Date.parse(now) },
    );

    await expect(service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      timeoutSeconds: 30,
      maxResultChars: 800,
    })).resolves.toMatchObject({
      timedOut: false,
      results: [],
      wait: { state: "settled", timeoutSeconds: 30, resumed: false },
    });
    expect(waitForWorkerResults).toHaveBeenCalledWith(
      [{ sessionId: WORKER, completionTarget: 1 }],
      30_000,
      800,
    );
  });

  it("returns a contradiction-first Scout wave digest instead of full cards per result", async () => {
    const second = "33333333-3333-4333-8333-333333333333";
    const card = (verdict: "SUPPORTED" | "REFUTED", finding: string) => ({
        question: "Does trust explain launch failure?",
        verdict,
        basis: "direct-source" as const,
        finding,
        evidence: ["src/providers/cursor/commands.ts:buildCursorScoutCommand"],
        coverage: "Inspected command construction.",
      });
    const cards = new Map([
      [WORKER, card("SUPPORTED", "Trust is required for fresh state.")],
      [second, card("REFUTED", "The failure happens after trust.")],
    ]);
    const records = new Map([
      [WORKER, {
        ...worker,
        profile: "scout" as const,
        provider: "cursor" as const,
        model: "composer",
        brief: {
          objective: "Probe trust",
          hypothesisId: "trust-gate",
          scope: ["src/**"],
          questions: ["Does trust explain launch failure?"],
          stopCondition: "Answer",
          budget: { maxWallClockMs: 30_000 },
        },
      }],
      [second, {
        ...worker,
        id: second,
        profile: "scout" as const,
        provider: "cursor" as const,
        model: "composer",
        brief: {
          objective: "Probe trust",
          hypothesisId: "trust-gate",
          scope: ["src/**"],
          questions: ["Does trust explain launch failure?"],
          stopCondition: "Answer",
          budget: { maxWallClockMs: 30_000 },
        },
      }],
    ]);
    const waitForWorkerResults = vi.fn(async () => ({
      timedOut: false,
      results: [
        {
          sessionId: WORKER,
          provider: "cursor",
          model: "composer",
          profile: "scout" as const,
          status: "completed" as const,
          completedTurns: 1,
          text: renderScoutDecisionCard(cards.get(WORKER)!),
        },
        {
          sessionId: second,
          provider: "cursor",
          model: "composer",
          profile: "scout" as const,
          status: "completed" as const,
          completedTurns: 1,
          text: renderScoutDecisionCard(cards.get(second)!),
        },
      ],
    }));
    const service = new AgentControlService(
      {
        get: (sessionId: string) => records.get(sessionId),
        scoutDecisionCard: (sessionId: string) => cards.get(sessionId),
        waitForWorkerResults,
      } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    const outcome = await service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [
        { sessionId: WORKER, completionTarget: 1 },
        { sessionId: second, completionTarget: 1 },
      ],
    });
    expect(outcome.scoutWave).toMatchObject({
      contradictionCount: 1,
      text: expect.stringContaining("CONFLICT"),
    });
    expect(outcome.results[0]!.text).toBe(
      "SUPPORTED · direct-source · Trust is required for fresh state.",
    );
    expect(outcome.results[0]!.text).not.toContain("EVIDENCE");
  });

  it.each(["EXCEPTION", "DECISION_REQUEST"] as const)(
    "settles early with bounded %s event summaries",
    async (kind) => {
      const result = {
        timedOut: true,
        results: [{ sessionId: WORKER, status: "working" as const }],
      };
      const waitForWorkerResults = vi.fn(async () => result);
      let projectionCount = 0;
      const projectEvents = vi.fn(() => ({
        events: projectionCount++ === 0 ? [] : [{
          eventId: `event-${kind}`,
          workerId: WORKER,
          taskId: "task-55",
          waveId: "wave-2c",
          sequence: 3,
          kind,
          severity: kind === "EXCEPTION" ? "error" : "warning",
          summary: `${kind} needs Orc input`,
          continuation: "awaiting-response",
          recommendedAction: "Review bounded facts",
          timestamp: now,
          // Persistence-only and raw-ish fields must never cross the wait contract.
          submissionHash: "a".repeat(64),
          evidenceRefs: ["transcript:private"],
        }],
        nextCursor: 1,
        hasMore: false,
      }));
      const coordination = {
        listSubjects: () => [{
          subjectId: WORKER,
          subjectKind: "worker",
          resources: { sessionId: WORKER },
        }],
        projectEvents,
      };
      const service = new AgentControlService(
        { get: () => worker, waitForWorkerResults } as never,
        { findBySessionId: vi.fn(async () => binding) } as never,
        { read: vi.fn() } as never,
        undefined,
        { workerCoordination: coordination as never },
      );

      const outcome = await service.waitForWorkers({
        actorSessionId: ACTOR,
        targets: [{ sessionId: WORKER, completionTarget: 1 }],
        timeoutSeconds: 30,
        settleOnIntervention: true,
      });

      expect(outcome).toMatchObject({
        timedOut: false,
        results: result.results,
        wait: { state: "intervention-required", segmentSeconds: 0 },
        intervention: {
          truncated: false,
          events: [{
            eventId: `event-${kind}`,
            workerId: WORKER,
            kind,
            summary: `${kind} needs Orc input`,
            recommendedAction: "Review bounded facts",
          }],
        },
      });
      expect(outcome.intervention?.events[0]).not.toHaveProperty("submissionHash");
      expect(outcome.intervention?.events[0]).not.toHaveProperty("evidenceRefs");
      expect(projectEvents).toHaveBeenCalledWith(expect.objectContaining({
        limit: 16,
        filter: expect.objectContaining({
          kinds: ["EXCEPTION", "DECISION_REQUEST"],
          intervention: "unresolved",
        }),
      }));
    },
  );

  it("keeps no-flag wait output and registry behavior byte-compatible", async () => {
    const waitForWorkerResults = vi.fn(async () => ({
      timedOut: false,
      results: [{ sessionId: WORKER, status: "completed", text: "done" }],
    }));
    const projectEvents = vi.fn(() => {
      throw new Error("no-flag wait must not inspect coordination events");
    });
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined,
      {
        now: () => Date.parse(now),
        workerCoordination: {
          listSubjects: vi.fn(),
          projectEvents,
        } as never,
      },
    );

    const outcome = await service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      timeoutSeconds: 30,
      maxResultChars: 800,
    });
    const normalized = {
      ...outcome,
      wait: { ...outcome.wait, waitId: "<wait-id>" },
    };

    expect(JSON.stringify(normalized)).toBe(JSON.stringify({
      timedOut: false,
      results: [{ sessionId: WORKER, status: "completed", text: "done" }],
      wait: {
        waitId: "<wait-id>",
        state: "settled",
        resumed: false,
        timeoutSeconds: 30,
        elapsedSeconds: 0,
        remainingSeconds: 30,
        segmentSeconds: 30,
      },
    }));
    expect(waitForWorkerResults).toHaveBeenCalledOnce();
    expect(waitForWorkerResults).toHaveBeenCalledWith(
      [{ sessionId: WORKER, completionTarget: 1 }],
      30_000,
      800,
    );
    expect(projectEvents).not.toHaveBeenCalled();
  });

  it("preserves completed-result replay idempotency before intervention projection", async () => {
    const replay = {
      timedOut: false,
      results: [{
        sessionId: WORKER,
        status: "completed" as const,
        retrieval: "replay" as const,
        text: "already completed",
      }],
    };
    const waitForWorkerResults = vi.fn(async () => replay);
    const projectEvents = vi.fn(() => {
      throw new Error("settled replay must win");
    });
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined,
      {
        workerCoordination: {
          listSubjects: vi.fn(),
          projectEvents,
        } as never,
      },
    );

    await expect(service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      settleOnIntervention: true,
    })).resolves.toMatchObject({
      timedOut: false,
      wait: { state: "settled" },
      results: [{ retrieval: "replay", text: "already completed" }],
    });
    expect(waitForWorkerResults).toHaveBeenCalledOnce();
    expect(projectEvents).not.toHaveBeenCalled();
  });

  it("preserves intervention opt-in when resuming across transport segments", async () => {
    let clock = 0;
    let pendingIntervention = false;
    const waitForWorkerResults = vi.fn(async (_targets: unknown, timeoutMs: number) => {
      clock += timeoutMs;
      return {
        timedOut: true,
        results: [{ sessionId: WORKER, status: "working" as const }],
      };
    });
    const coordination = {
      listSubjects: () => [{
        subjectId: WORKER,
        subjectKind: "worker",
        resources: { sessionId: WORKER },
      }],
      projectEvents: () => ({
        events: pendingIntervention
          ? [{
            eventId: "pending-decision",
            workerId: WORKER,
            taskId: "task-55",
            sequence: 4,
            kind: "DECISION_REQUEST",
            severity: "warning",
            summary: "Choose rollout path",
            continuation: "awaiting-response",
            timestamp: now,
          }]
          : [],
        nextCursor: 0,
        hasMore: false,
      }),
    };
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined,
      {
        now: () => clock,
        segmentSeconds: 90,
        interventionPollMs: 90_000,
        workerCoordination: coordination as never,
      },
    );

    const first = await service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      timeoutSeconds: 600,
      settleOnIntervention: true,
    });
    expect(first.wait).toMatchObject({ state: "incomplete", resumed: false });

    pendingIntervention = true;
    const resumed = await service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      timeoutSeconds: 600,
      waitId: first.wait.waitId,
    });
    expect(resumed).toMatchObject({
      timedOut: false,
      wait: {
        waitId: first.wait.waitId,
        state: "intervention-required",
        resumed: true,
      },
      intervention: {
        events: [{ eventId: "pending-decision", kind: "DECISION_REQUEST" }],
      },
    });
  });

  it("honors a 600-second wait across segments that each return before an MCP client deadline", async () => {
    let clock = 0;
    const waitForWorkerResults = vi.fn(async (_targets: unknown, timeoutMs: number) => {
      clock += timeoutMs;
      return { timedOut: true, results: [{ sessionId: WORKER, status: "working" }] };
    });
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined,
      { now: () => clock, segmentSeconds: 90 },
    );
    const call = (waitId?: string) => service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      timeoutSeconds: 600,
      ...(waitId === undefined ? {} : { waitId }),
    });

    const first = await call();
    expect(first).toMatchObject({
      timedOut: true,
      wait: {
        state: "incomplete",
        resumed: false,
        timeoutSeconds: 600,
        elapsedSeconds: 90,
        remainingSeconds: 510,
        segmentSeconds: 90,
        resume: { tool: "cyberdeck_workers_wait" },
      },
    });
    expect(first.results[0]).toMatchObject({ status: "working" });

    let latest = first;
    while (latest.wait.state === "incomplete") {
      latest = await call(latest.wait.waitId);
      expect(latest.wait.waitId).toBe(first.wait.waitId);
      expect(latest.wait.resumed).toBe(true);
    }

    expect(latest.wait).toMatchObject({ state: "timed-out", remainingSeconds: 0, elapsedSeconds: 600 });
    expect(latest.timedOut).toBe(true);
    // The whole logical budget was served without any single call outliving a client deadline.
    expect(waitForWorkerResults.mock.calls.map(([, timeoutMs]) => timeoutMs)).toEqual([
      90_000, 90_000, 90_000, 90_000, 90_000, 90_000, 60_000,
    ]);
  });

  it("clamps a short wait to the caller's own timeout instead of the segment length", async () => {
    const waitForWorkerResults = vi.fn(async () => ({ timedOut: false, results: [] }));
    // The segment is the caller's remaining budget, so it is measured, not fixed: the ticket records
    // a deadline and the segment is what is left of it. Against a real clock a millisecond spent
    // between those two reads makes this 4999, which is why the clock is frozen rather than the
    // assertion loosened — 5000 exactly is the property under test.
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined,
      { now: () => 0 },
    );

    await expect(service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      timeoutSeconds: 5,
    })).resolves.toMatchObject({ timedOut: false, wait: { state: "settled" } });
    expect(waitForWorkerResults).toHaveBeenCalledWith(expect.anything(), 5_000, 1_200);
  });

  it("refuses to resume another orchestrator's wait ticket", async () => {
    let clock = 0;
    const service = new AgentControlService(
      {
        get: () => worker,
        waitForWorkerResults: async () => {
          clock += 90_000;
          return { timedOut: true, results: [] };
        },
      } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined,
      { now: () => clock, segmentSeconds: 90 },
    );

    const first = await service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      timeoutSeconds: 600,
    });
    const otherActor = "33333333-3333-4333-8333-333333333333";
    await expect(service.waitForWorkers({
      actorSessionId: otherActor,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      timeoutSeconds: 600,
      waitId: first.wait.waitId,
    })).rejects.toMatchObject({ code: "ACTOR_NOT_AUTHORIZED" });
  });

  it("starts a fresh logical wait when a ticket is unknown or already expired", async () => {
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults: async () => ({ timedOut: false, results: [] }) } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
    );

    const result = await service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 1 }],
      waitId: "44444444-4444-4444-8444-444444444444",
    });
    expect(result.wait).toMatchObject({ resumed: false, state: "settled" });
    expect(result.wait.waitId).not.toBe("44444444-4444-4444-8444-444444444444");
  });

  it("lists thread status by default and pages instead of returning every field", async () => {
    const threads = Array.from({ length: 5 }, (_, index) => ({
      ...worker,
      id: crypto.randomUUID(),
      createdAt: new Date(Date.parse(now) - index).toISOString(),
      name: `worker-${index}`,
      attentionState: "working" as const,
      latestPreview: "x".repeat(3_000),
      launchRecord: { mode: "launch" } as never,
    }));
    const service = new AgentControlService(
      { list: () => threads } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    const page = await service.listThreads({ actorSessionId: ACTOR, limit: 2 });
    expect(page).toMatchObject({ view: "status", total: 5, cursor: 0, returned: 2, nextCursor: 2 });
    expect(page.threads[0]).toEqual({
      id: threads[0]!.id,
      name: "worker-0",
      provider: "codex",
      executionState: "active",
      attentionState: "working",
    });

    const last = await service.listThreads({ actorSessionId: ACTOR, limit: 2, cursor: 4 });
    expect(last).toMatchObject({ returned: 1 });
    expect(last).not.toHaveProperty("nextCursor");

    const full = await service.listThreads({ actorSessionId: ACTOR, view: "full", limit: 1 });
    const record = full.threads[0] as SessionRecord;
    expect(record.latestPreview).toHaveLength(200);
    expect(record).not.toHaveProperty("launchRecord");
    expect(JSON.stringify(page).length).toBeLessThan(JSON.stringify(full).length);
  });

  it("lists eight new threads at offset zero when 799 visible threads become 807", async () => {
    const records = Array.from({ length: 807 }, (_, index) => ({
      ...worker,
      id: `10000000-0000-4000-8000-${String(index).padStart(12, "0")}`,
      createdAt: new Date(Date.parse(now) - 807 + index).toISOString(),
    }));
    const registry = records.slice(0, 799);
    const workerTruth = vi.fn();
    const control = new AgentControlService(
      { list: () => registry, workerTruth } as never,
      { findBySessionId: async () => binding } as never,
      {} as never,
    );
    const list = (cursor: number) => control.listThreads({ actorSessionId: ACTOR, cursor, limit: 16 });
    const before = await list(0);
    expect(before).toMatchObject({ total: 799, nextCursor: 16 });
    registry.push(...records.slice(799));
    const first = await list(0);
    const tail = await list(799);
    expect(first).toMatchObject({ view: "status", total: 807, returned: 16, nextCursor: 16 });
    expect(first.threads.map(t => t.id)).toEqual(records.slice(-16).reverse().map(t => t.id));
    expect(tail.threads.map(t => t.id)).toEqual(records.slice(0, 8).reverse().map(t => t.id));
    expect(tail).not.toHaveProperty("nextCursor");
    // Arrivals shift offsets. Resume can repeat IDs and miss the new arrivals.
    const resumed = await list(before.nextCursor!);
    expect(resumed.threads.slice(0, 8)).toEqual(before.threads.slice(8));
    expect(workerTruth).toHaveBeenCalledTimes(16 + 16 + 8 + 16);
    expect(registry).toEqual(records);
  });

  it.each(["status", "full"] as const)("lists scoped %s threads in stable creation order across tied pages", async view => {
    const thread = (n: number, time: string) => ({
      ...worker, id: `10000000-0000-4000-8000-00000000000${n}`, createdAt: `2026-07-22T11:00:${time}Z`,
    });
    const oldest = { ...thread(4, "00"), pinned: true, displayOrder: 0 };
    const tied = [thread(1, "00.100"), thread(2, "00.100"), thread(3, "00.1")] as const;
    const newest = thread(5, "00.1001");
    const records = [
      oldest, { ...worker, id: ACTOR }, tied[2], newest, { ...worker, cwd: "/elsewhere" }, tied[0], tied[1],
    ];
    const control = new AgentControlService(
      { list: () => records } as never,
      { findBySessionId: async () => binding } as never,
      {} as never,
    );
    const list = (cursor: number) => control.listThreads({ actorSessionId: ACTOR, cursor, view, limit: 2 });
    const expected = [newest, ...tied, oldest].map(t => t.id);
    const seen: string[] = [];
    for (const cursor of [0, 2, 4, 5, 99]) {
      const page = await list(cursor);
      records.reverse();
      expect(await list(cursor)).toEqual(page);
      expect(page).toMatchObject({ view, cursor, total: 5, returned: expected.slice(cursor, cursor + 2).length });
      if (cursor < 4) expect(page.nextCursor).toBe(cursor + 2);
      else expect(page).not.toHaveProperty("nextCursor");
      seen.push(...page.threads.map(t => t.id));
    }
    expect(seen).toEqual(expected);
  });

  it("batch-starts workers and preserves independent validation errors", async () => {
    const start = vi.fn(async (request) => ({ ...worker, ...request, id: crypto.randomUUID() }));
    const service = new AgentControlService(
      { start } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      {} as never,
    );

    const results = await service.startWorkers({
      actorSessionId: ACTOR,
      workers: [
        { provider: "codex", model: "gpt-5.6-sol", effort: "low", cwd: "/repo/one", prompt: "Ping" },
        { provider: "codex", model: "sol", effort: "low", cwd: "/repo/one", prompt: "Ping" },
      ],
    });

    expect(results).toEqual([
      expect.objectContaining({ ok: true, provider: "codex", model: "gpt-5.6-sol" }),
      expect.objectContaining({
        ok: false,
        provider: "codex",
        model: "sol",
        error: expect.objectContaining({ code: "MODEL_ID_NOT_CANONICAL" }),
      }),
    ]);
    expect(start).toHaveBeenCalledOnce();
  });
});

describe("AgentControlService actor description", () => {
  const SUCCESSOR = "55555555-5555-4555-8555-555555555555";
  const orchestrator: SessionRecord = {
    ...worker,
    id: ACTOR,
    kind: "orchestrator",
    role: "orchestrator",
    orchestratorScope: "fleet",
  };
  const fleetBinding: OrchestratorBinding = {
    ...binding,
    key: "fleet",
    scope: { kind: "fleet" },
    grant: { ...binding.grant, scope: { kind: "fleet" } },
  };

  function service(
    record: SessionRecord | undefined,
    store: { findBySessionId?: unknown; get?: unknown },
  ) {
    return new AgentControlService(
      {
        list: () => (record === undefined ? [] : [record]),
        get: (id: string) => {
          if (record === undefined || record.id !== id) throw new Error("SESSION_NOT_FOUND");
          return record;
        },
      } as never,
      {
        findBySessionId: vi.fn(async () => undefined),
        get: vi.fn(async () => undefined),
        ...store,
      } as never,
      {} as never,
    );
  }

  it("reports a live binding, its scope key, and the capabilities actually held", async () => {
    const control = service(orchestrator, { findBySessionId: vi.fn(async () => fleetBinding) });
    await expect(control.describeActor(ACTOR)).resolves.toMatchObject({
      status: "bound",
      bound: true,
      familyKey: "fleet",
      familyHolderSessionId: ACTOR,
      capabilities: ["thread.list", "thread.read", "worker.start"],
      executionState: "active",
    });
  });

  it("keeps resolving the same actor across /clear, because the grant binds the session", async () => {
    // /clear replaces the provider conversation but not the Cyberdeck session record, so the
    // session UUID the MCP server carries in --actor-session still resolves to its own binding.
    const findBySessionId = vi.fn(async (id: string) => id === ACTOR ? fleetBinding : undefined);
    const control = service(orchestrator, { findBySessionId });
    // The listing is a projected page now, so the binding shows up as a page that resolves at all
    // rather than as a bare array; the actor itself is never one of its own visible threads.
    await expect(control.listThreads(ACTOR)).resolves.toMatchObject({
      view: "status",
      threads: [],
      total: 0,
    });
    await expect(control.describeActor(ACTOR)).resolves.toMatchObject({ status: "bound" });
  });

  it("names the successor holding the scope without lending it the successor's grant", async () => {
    const rebound = { ...fleetBinding, sessionId: SUCCESSOR };
    const control = service(orchestrator, { get: vi.fn(async () => rebound) });
    const description = await control.describeActor(ACTOR);
    expect(description).toMatchObject({
      status: "orphaned",
      bound: false,
      familyKey: "fleet",
      familyHolderSessionId: SUCCESSOR,
    });
    expect(description.capabilities).toBeUndefined();
    expect(description.remedy).toContain(SUCCESSOR);
  });

  it("separates an unknown session from a known session that holds no binding", async () => {
    await expect(service(undefined, {}).describeActor(ACTOR)).resolves.toMatchObject({
      status: "unknown-session",
      bound: false,
    });
    await expect(service(orchestrator, {}).describeActor(ACTOR)).resolves.toMatchObject({
      status: "unbound",
      bound: false,
      familyKey: "fleet",
    });
  });

  it("fails an orphaned tool call with a distinct code instead of a bare denial", async () => {
    const control = service(orchestrator, {
      get: vi.fn(async () => ({ ...fleetBinding, sessionId: SUCCESSOR })),
    });
    await expect(control.listThreads(ACTOR)).rejects.toMatchObject({
      code: "ACTOR_BINDING_ORPHANED",
      message: expect.stringContaining(SUCCESSOR),
    });
    await expect(service(undefined, {}).listThreads(ACTOR)).rejects.toMatchObject({
      code: "ACTOR_NOT_AUTHORIZED",
      message: expect.stringContaining("unknown-session"),
    });
  });
});

describe("AgentControlService Orc peer control", () => {
  const TARGET = "66666666-6666-4666-8666-666666666666";
  const CHILD = "77777777-7777-4777-8777-777777777777";
  const actor: SessionRecord = {
    ...worker,
    id: ACTOR,
    kind: "orchestrator",
    role: "orchestrator",
    orchestratorScope: "fleet",
  };
  const target: SessionRecord = {
    ...worker,
    id: TARGET,
    kind: "orchestrator",
    role: "orchestrator",
    orchestratorScope: "fleet",
    generation: 3,
    executionState: "errored",
    attentionState: "failed",
    exitCode: null,
    childIds: [],
  };
  const controlBinding: OrchestratorBinding = {
    ...binding,
    key: "fleet",
    scope: { kind: "fleet" },
    grant: {
      ...binding.grant,
      capabilities: [
        ...binding.grant.capabilities,
        "orchestrator.inspect",
        "orchestrator.stop",
      ],
      scope: { kind: "fleet" },
    },
  };
  const targetBinding: OrchestratorBinding = {
    ...controlBinding,
    key: `fleet:peer:${TARGET}`,
    kind: "peer",
    sessionId: TARGET,
    grant: { ...controlBinding.grant, subjectSessionId: TARGET },
  };

  function control(overrides: {
    actor?: SessionRecord;
    target?: SessionRecord;
    child?: SessionRecord;
    targetBinding?: OrchestratorBinding;
    stopRequested?: boolean;
    onAudit?: (event: BrokerEvent, records: Map<string, SessionRecord>) => void;
  } = {}) {
    const records = new Map<string, SessionRecord>([
      [ACTOR, overrides.actor ?? actor],
      [TARGET, overrides.target ?? target],
      ...(overrides.child === undefined ? [] : [[CHILD, overrides.child] as const]),
    ]);
    let stopRequested = overrides.stopRequested ?? false;
    const stop = vi.fn(async (sessionId: string) => {
      stopRequested = true;
      records.set(sessionId, {
        ...records.get(sessionId)!,
        executionState: "cancelled",
        attentionState: "stopping",
      });
    });
    const forceStop = vi.fn((sessionId: string) => {
      records.set(sessionId, {
        ...records.get(sessionId)!,
        executionState: "cancelled",
        attentionState: "stopped",
        exitCode: 0,
      });
    });
    const append = vi.fn(async (event: BrokerEvent) => {
      overrides.onAudit?.(event, records);
    });
    const service = new AgentControlService(
      {
        get: (sessionId: string) => {
          const record = records.get(sessionId);
          if (record === undefined) throw Object.assign(new Error("missing"), { code: "SESSION_NOT_FOUND" });
          return record;
        },
        ownsProcess: (sessionId: string) => records.get(sessionId)?.exitCode === null,
        isStopRequested: () => stopRequested,
        stopRequestedAt: () => stopRequested ? "2026-07-22T11:59:00.000Z" : undefined,
        workerTruth: () => ({ state: "idle", completedTurns: 0, canonicalTurns: 0, pendingInstructions: 0,
          modalOpen: false, composerOccupied: false, terminal: false, detail: "Fixture orchestrator is idle" }),
        stop,
        forceStop,
      } as never,
      {
        findBySessionId: vi.fn(async (sessionId: string) =>
          sessionId === ACTOR ? controlBinding : sessionId === TARGET ? overrides.targetBinding ?? targetBinding : undefined),
      } as never,
      {} as never,
      undefined,
      {
        audit: { append },
        now: () => Date.parse(now),
      },
    );
    return { service, stop, forceStop, append };
  }

  it("inspects durable identity, generation, binding, and child impact without inventing a heartbeat", async () => {
    const child = { ...worker, id: CHILD, parentSessionId: TARGET };
    const { service } = control({
      target: { ...target, childIds: [CHILD] },
      child,
    });

    await expect(service.inspectOrchestrator({
      actorSessionId: ACTOR,
      targetSessionId: TARGET,
    })).resolves.toMatchObject({
      outcome: "INSPECTED",
      target: {
        sessionId: TARGET,
        generation: 3,
        executionState: "errored",
        processOwnedByBroker: true,
        lastHeartbeatAt: null,
      },
      binding: { bound: true, key: `fleet:peer:${TARGET}` },
      impact: { childCount: 1, nonTerminalChildIds: [CHILD] },
    });
  });

  it("inspects the peer's full persisted creator, mutation, approval and lineage depth", async () => {
    const createdBy = {
      sessionId: ACTOR,
      mutationId: "inspect-approved-peer",
      depth: 1,
      approval: { kind: "per-create" as const, quote: "yes, create it", channel: "remote-control" as const },
    };
    const { service } = control({ targetBinding: { ...targetBinding, createdBy } });
    const result = await service.inspectOrchestrator({ actorSessionId: ACTOR, targetSessionId: TARGET });
    expect(result).toMatchObject({
      outcome: "INSPECTED", binding: { bound: true, key: targetBinding.key, createdBy, controlLease: null },
    });
    expect(result.binding?.createdBy).toEqual(createdBy);
  });

  it("fails closed on generation races and healthy live targets", async () => {
    const stale = control();
    await expect(stale.service.stopOrchestrator({
      actorSessionId: ACTOR,
      targetSessionId: TARGET,
      expectedGeneration: 2,
      reason: "stale controller",
    })).resolves.toMatchObject({ outcome: "TARGET_CHANGED", mode: "graceful" });
    expect(stale.stop).not.toHaveBeenCalled();

    const healthy = control({ target: { ...target, executionState: "active", attentionState: "done" } });
    await expect(healthy.service.stopOrchestrator({
      actorSessionId: ACTOR,
      targetSessionId: TARGET,
      expectedGeneration: 3,
      reason: "replace controller",
    })).resolves.toMatchObject({ outcome: "APPROVAL_REQUIRED" });
    expect(healthy.stop).not.toHaveBeenCalled();
  });

  it("rechecks generation after the durable audit write before signaling the target", async () => {
    const raced = control({
      onAudit: (event, records) => {
        if (event.type !== "orchestrator.stop.requested") return;
        records.set(TARGET, {
          ...records.get(TARGET)!,
          generation: 4,
          executionState: "active",
          attentionState: "done",
        });
      },
    });

    await expect(raced.service.stopOrchestrator({
      actorSessionId: ACTOR,
      targetSessionId: TARGET,
      expectedGeneration: 3,
      reason: "failed provider loop",
    })).resolves.toMatchObject({
      outcome: "TARGET_CHANGED",
      target: { generation: 4 },
    });
    expect(raced.stop).not.toHaveBeenCalled();
    expect(raced.forceStop).not.toHaveBeenCalled();
  });

  it("requires worker handoff and never stops children implicitly", async () => {
    const child = { ...worker, id: CHILD, parentSessionId: TARGET };
    const { service, stop } = control({
      target: { ...target, childIds: [CHILD] },
      child,
    });

    await expect(service.stopOrchestrator({
      actorSessionId: ACTOR,
      targetSessionId: TARGET,
      expectedGeneration: 3,
      reason: "recover stale controller",
    })).resolves.toMatchObject({
      outcome: "REQUIRES_HANDOFF",
      impact: { nonTerminalChildIds: [CHILD] },
    });
    expect(stop).not.toHaveBeenCalled();
  });

  it("gracefully stops only a failed Orc and audits both request and result", async () => {
    const { service, stop, forceStop, append } = control();
    const result = await service.stopOrchestrator({
      actorSessionId: ACTOR,
      targetSessionId: TARGET,
      expectedGeneration: 3,
      reason: "failed provider loop",
    });

    expect(result).toMatchObject({ outcome: "STOP_REQUESTED", mode: "graceful" });
    expect(stop).toHaveBeenCalledExactlyOnceWith(TARGET);
    expect(forceStop).not.toHaveBeenCalled();
    expect(append.mock.calls.map(([event]) => event.type)).toEqual([
      "orchestrator.stop.requested",
      "orchestrator.stop.result",
    ]);
    expect(append.mock.calls[0]?.[0]).toMatchObject({
      sessionId: TARGET,
      data: {
        actorSessionId: ACTOR,
        targetSessionId: TARGET,
        observedGeneration: 3,
        mode: "graceful",
        authorityPath: "scoped-capability-grant",
      },
    });
  });

  it("allows force only after graceful stop is pending", async () => {
    const denied = control();
    await expect(denied.service.stopOrchestrator({
      actorSessionId: ACTOR,
      targetSessionId: TARGET,
      expectedGeneration: 3,
      reason: "graceful stop timed out",
    }, "force")).resolves.toMatchObject({ outcome: "DENIED", mode: "force" });
    expect(denied.forceStop).not.toHaveBeenCalled();

    const allowed = control({
      target: { ...target, executionState: "cancelled", attentionState: "stopping" },
      stopRequested: true,
    });
    await expect(allowed.service.stopOrchestrator({
      actorSessionId: ACTOR,
      targetSessionId: TARGET,
      expectedGeneration: 3,
      reason: "graceful stop timed out",
    }, "force")).resolves.toMatchObject({ outcome: "STOPPED", mode: "force" });
    expect(allowed.forceStop).toHaveBeenCalledExactlyOnceWith(TARGET);
  });

  it("denies peer control when the caller itself is no longer active", async () => {
    const { service } = control({
      actor: { ...actor, executionState: "errored", attentionState: "failed" },
    });
    await expect(service.stopOrchestrator({
      actorSessionId: ACTOR,
      targetSessionId: TARGET,
      expectedGeneration: 3,
      reason: "replace stale controller",
    })).resolves.toMatchObject({
      outcome: "DENIED",
      reason: expect.stringContaining("not an active Cyberdeck orchestrator"),
    });
  });
});

describe("AgentControlService.waitForWorkers and the notification feed", () => {
  it("consumes the settled record for every target it delivers, completed or terminal (row 12)", async () => {
    const results = [
      {
        sessionId: WORKER,
        provider: "codex",
        status: "completed",
        completedTurns: 2,
        text: "done",
        truth: { state: "idle", terminal: false, completedTurns: 2, canonicalTurns: 1, pendingInstructions: 0, composerOccupied: false, modalOpen: false, detail: "Idle" },
        retrieval: "fresh",
      },
      {
        sessionId: "33333333-3333-4333-8333-333333333333",
        provider: "codex",
        status: "failed",
        completedTurns: 0,
        text: "exit 1",
        truth: { state: "failed", terminal: true, completedTurns: 0, canonicalTurns: 0, pendingInstructions: 0, composerOccupied: false, modalOpen: false, detail: "exited 1" },
      },
    ];
    const acknowledgeByDedupeKey = vi.fn(async () => undefined);
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults: vi.fn(async () => ({ timedOut: false, results })) } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined,
      { notifications: { acknowledgeByDedupeKey } },
    );
    await service.waitForWorkers({
      actorSessionId: ACTOR,
      targets: [{ sessionId: WORKER, completionTarget: 2 }, { sessionId: "33333333-3333-4333-8333-333333333333", completionTarget: 1 }],
    });
    const controllerId = orchestratorController(binding).controllerId;
    expect(acknowledgeByDedupeKey.mock.calls).toEqual([
      [controllerId, `settled:${WORKER}:2`, "wait"],
      [controllerId, "settled:33333333-3333-4333-8333-333333333333:terminal", "wait"],
    ]);
  });

  it("acknowledges the completion target the wait asked for, not the turns completed since", async () => {
    const results = [{
      sessionId: WORKER, provider: "codex", status: "completed", completedTurns: 2, text: "done",
      truth: { state: "idle", terminal: false, completedTurns: 2, canonicalTurns: 2, pendingInstructions: 0, composerOccupied: false, modalOpen: false, detail: "Idle" },
    }];
    const acknowledgeByDedupeKey = vi.fn(async () => undefined);
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults: vi.fn(async () => ({ timedOut: false, results })) } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined,
      { notifications: { acknowledgeByDedupeKey } },
    );
    await service.waitForWorkers({ actorSessionId: ACTOR, targets: [{ sessionId: WORKER, completionTarget: 1 }] });
    // Turn 2's settled record is new work the feed still owes; only the requested turn is consumed.
    expect(acknowledgeByDedupeKey.mock.calls).toEqual([
      [orchestratorController(binding).controllerId, `settled:${WORKER}:1`, "wait"],
    ]);
  });

  it("survives an inbox that refuses the acknowledgement", async () => {
    const results = [{
      sessionId: WORKER, provider: "codex", status: "completed", completedTurns: 1, text: "done",
      truth: { state: "idle", terminal: false, completedTurns: 1, canonicalTurns: 1, pendingInstructions: 0, composerOccupied: false, modalOpen: false, detail: "Idle" },
    }];
    const service = new AgentControlService(
      { get: () => worker, waitForWorkerResults: vi.fn(async () => ({ timedOut: false, results })) } as never,
      { findBySessionId: vi.fn(async () => binding) } as never,
      { read: vi.fn() } as never,
      undefined,
      { notifications: { acknowledgeByDedupeKey: vi.fn(async () => { throw new Error("store closed"); }) } },
    );
    await expect(service.waitForWorkers({ actorSessionId: ACTOR, targets: [{ sessionId: WORKER, completionTarget: 1 }] }))
      .resolves.toMatchObject({ wait: { state: "settled" } });
  });
});
