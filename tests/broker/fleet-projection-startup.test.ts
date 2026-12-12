import { EventEmitter } from "node:events";
import { afterEach, expect, it, vi } from "vitest";
import { FleetProjection } from "../../src/broker/fleet-projection.js";
import { fleetMethods } from "../../src/broker/server/fleet-methods.js";
import type { BrokerServerOptions, ConnectionContext } from "../../src/broker/server/options.js";
import { runFleet } from "../../src/client/fleet/runtime.js";
import { CodexNativeAgentSources } from "../../src/persistence/codex-native-agent-sources.js";

afterEach(() => { vi.useRealTimers(); });

function fixture(count = 1) {
  const timestamp = "2026-12-12T00:00:00.000Z";
  const sessions = Array.from({ length: count }, (_, index) => ({
    id: String(index), name: `Managed ${index}`, kind: "worker", provider: "codex", generation: 1,
    cwd: "/repo", sandbox: "read-only", detached: true, attachmentState: "detached", childIds: [],
    createdAt: timestamp, updatedAt: timestamp, executionState: index < 24 ? "active" : "exited",
    pid: index + 1, exitCode: index < 24 ? null : 0,
  }));
  const registry = {
    list: () => sessions, get: (id: string) => sessions[Number(id)], onSessionUpdate: () => () => {},
    workerTruth: () => undefined, runtimePresence: (id: string) => Number(id) < 24 ? "present" : "absent",
  };
  const workerCoordination = { listSubjects: () => [{ subjectKind: "worker", subjectId: "0", resources: { sessionId: "0" },
    origin: {}, lifecycle: "working", lease: { state: "orphaned" } }] };
  return { registry, workerCoordination };
}

// Each run gets a fresh connection to the same projection. Only the transport and ancillary RPCs are stubbed.
function launch(fleetProjection: FleetProjection) {
  const context = {} as ConnectionContext;
  const client = {
    fleetProjection: true, onClose: () => () => {}, close() {},
    request: async (method: string, params: unknown) => method === "fleet.snapshot"
      ? fleetMethods[method]!({ fleetProjection } as never, context, { params } as never) : {},
  };
  const writes: string[] = [];
  const started = performance.now();
  const result = runFleet(client as never, new EventEmitter(), {
    columns: 120, rows: 32, write: chunk => writes.push(String(chunk)),
  }).then(() => performance.now() - started, (error: Error) => error.message);
  return { context, writes, result };
}

it("paints managed Fleet on every launch during sustained 2400ms native discovery", async () => {
  vi.useFakeTimers();
  let completed = 0;
  const read = async () => {
    await new Promise(resolve => setTimeout(resolve, 4));
    completed++;
    return undefined;
  };
  const nativeAgents = new CodexNativeAgentSources({ orchestratorHome: "/fixture/orcs", workerHome: "/fixture/workers",
    bindings: { read } as never });
  const projection = new FleetProjection({ ...fixture(600), nativeAgents,
    fleetProjects: { list: async () => ["/repo"] } } as unknown as BrokerServerOptions);
  const launches = [];
  for (let i = 0; i < 3; i++) {
    launches.push(launch(projection));
    await vi.advanceTimersByTimeAsync(5_001);
  }
  expect(completed).toBe(1_800);
  expect(await Promise.all(launches.map(run => run.result))).toEqual(Array(3).fill(expect.any(Number)));
  for (const { result, context, writes } of launches) {
    expect(await result).toBeLessThanOrEqual(2_000);
    expect(writes).toHaveLength(1);
    expect(writes[0]).toContain("Managed 0");
    expect(writes[0]).toMatch(/native.*pending/i);
    const snapshot = context.fleetProjection!.snapshot;
    expect(snapshot.threads).toHaveLength(600);
    expect(snapshot.threads[0]?.coordination?.adoptable).toBe(true);
    expect(snapshot.projects).toEqual(["/repo"]);
    expect(snapshot.nativeAgentNotice).toMatch(/pending/i);
  }
  expect(vi.getTimerCount()).toBe(0);
});

it("starts with current custody and a pending notice even when both project reads stall", async () => {
  vi.useFakeTimers();
  let release!: (value: string[]) => void;
  const held = new Promise<string[]>(resolve => { release = resolve; });
  const list = vi.fn(() => held);
  const { registry, workerCoordination } = fixture();
  const nativeAgents = { list: async () => [{ record: { ...registry.list()[0], id: "child", name: "Native" },
    nativeAgent: { rootSessionId: "0", rootGeneration: 1 }, runtimePresence: "unknown" }] };
  const projection = new FleetProjection({ registry, workerCoordination, nativeAgents,
    fleetProjects: { list } } as unknown as BrokerServerOptions);
  try {
    for (let i = 0; i < 3; i++) {
      const { result, context, writes } = launch(projection);
      await vi.advanceTimersByTimeAsync(5_001);
      expect(await result).toBeLessThanOrEqual(2_000);
      expect(writes[0]).toContain("Managed 0");
      expect(writes[0]).toMatch(/project.*pending/i);
      expect(context.fleetProjection!.snapshot.threads[0]?.coordination?.adoptable).toBe(true);
      if (i < 2) {
        expect(context.fleetProjection!.snapshot.threads[1]?.record.id).toBe("child");
        expect(context.fleetProjection!.snapshot.nativeAgentNotice).toBeUndefined();
      }
    }
    expect(list).toHaveBeenCalledTimes(2);
  } finally { release(["/obsolete"]); }
  await vi.advanceTimersByTimeAsync(0);
  list.mockResolvedValueOnce(["/current"]);
  const recovered = launch(projection);
  await vi.advanceTimersByTimeAsync(0);
  expect(recovered.context.fleetProjection!.snapshot.projects).toEqual(["/current"]);
  expect(recovered.writes[0]).not.toMatch(/project.*pending/i);
  expect(vi.getTimerCount()).toBe(0);
});
