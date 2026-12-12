import { randomUUID } from "node:crypto";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import { FleetProjection, type RetainedFleetProjection } from "../../src/broker/fleet-projection.js";
import { ObservedWorkerCoordinationService } from "../../src/broker/observed-worker-coordination.js";
import type { BrokerServerOptions } from "../../src/broker/server/options.js";
import type { WorkerCoordinationRepository } from "../../src/broker/worker-coordination-ports.js";
import { FleetSnapshotFeed } from "../../src/client/fleet/snapshot-feed.js";
import type { FleetProjectionSnapshot } from "../../src/domain/fleet-projection.js";
import type { ControllerIdentity } from "../../src/domain/worker-coordination.js";
import { OrchestratorStore } from "../../src/persistence/orchestrator-store.js";
import { WorkerCoordinationStore } from "../../src/persistence/worker-coordination-store.js";

const directories: string[] = [];
async function temporaryDirectory() {
  const directory = await mkdtemp(join(tmpdir(), "fleet-projection-"));
  directories.push(directory);
  return directory;
}
afterEach(async () => {
  vi.useRealTimers();
  await Promise.all(directories.splice(0).map(directory => rm(directory, { recursive: true, force: true })));
});

function gate<T = void>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(done => { resolve = done; });
  return { promise, resolve };
}

function fixture() {
  const sessions = Array.from({ length: 5 }, () => ({ id: randomUUID(), generation: 1, name: "original" }));
  const registry = {
    list: () => sessions, get: (id: string) => sessions.find(row => row.id === id),
    onSessionUpdate: () => () => {}, runtimePresence: () => "present", workerTruth: () => undefined,
  };
  return { registry, sessions, a: sessions[0]!.id, b: sessions[1]!.id };
}

function owner(name: string): ControllerIdentity {
  return { controllerId: name, familyId: name, scope: { kind: "session-family", scopeId: name } };
}

async function coordination(store: WorkerCoordinationRepository, ids: string[], clock: () => number, leaseDurationMs = 30_000) {
  const now = () => new Date(clock()).toISOString();
  const service = new ObservedWorkerCoordinationService({ store, now, leaseDurationMs });
  await service.initialize();
  for (const id of ids) await service.registerSubject({
    mutationId: randomUUID(), subjectId: id, actor: owner("old"), controller: owner("old"), lifecycle: "working",
    origin: { creatorControllerId: "old", threadId: id, taskId: id, createdAt: now() },
    resources: { sessionId: id, eventStreamId: id }, reason: "initial ownership",
  });
  return service;
}

it.each(["across validation deadline", "before observer notification"])(
  "projects both members of a committed handoff %s", async race => {
    const directory = await temporaryDirectory(), store = new WorkerCoordinationStore(directory);
    const { registry, a, b } = fixture();
    let now = 0;
    const service = await coordination(store, [a, b], () => now);
    const entered = gate(), projects = gate<string[]>();
    const path = join(directory, "preferences");
    const list = vi.fn(() => Promise.resolve(["/repo"]));
    const projection = new FleetProjection({ registry, workerCoordination: service,
      fleetPreferences: { path }, fleetProjects: { list } } as unknown as BrokerServerOptions, () => now);
    const owners = (snapshot: FleetProjectionSnapshot) =>
      snapshot.threads.slice(0, 2).map(row => row.coordination?.currentController?.controllerId);
    const { retained } = await projection.read();
    expect(owners(retained.snapshot)).toEqual(["old", "old"]);
    now = 1_900;
    await service.reconcileLifecycle({ mutationId: randomUUID(), subjectId: a, lifecycle: "waiting", reason: "waiting" });
    await writeFile(path, "change");
    list.mockImplementationOnce(() => { entered.resolve(); return projects.promise; });
    const pending = projection.read(retained.version, retained);
    await entered.promise;

    const events: string[] = [];
    service.onHandoffCommitted(() => events.push("observed"));
    const append = store.append.bind(store);
    const get = service.getSubject.bind(service);
    const record = (controller?: string) => { if (controller === "new") events.push("read new"); };
    vi.spyOn(service, "getSubject").mockImplementation(id => {
      const row = get(id);
      record(row?.lease.controller?.controllerId);
      return row;
    });
    const all = service.listSubjects.bind(service);
    vi.spyOn(service, "listSubjects").mockImplementation(() => {
      const rows = all();
      record(rows[0]?.lease.controller?.controllerId);
      return rows;
    });
    now = race === "across validation deadline" ? 2_001 : 1_910;
    vi.spyOn(store, "append").mockImplementationOnce(async transaction => {
      await append(transaction);
      events.push("appended");
      // Release between synchronous installation of the fsynced batch and post-commit observation.
      if (race === "before observer notification") queueMicrotask(() => projects.resolve(["/repo"]));
    });
    const result = await service.handoffBatch({ mutationId: randomUUID(), actor: owner("operator"),
      recipient: owner("new"), recipientSessionId: randomUUID(), directive: "Take over both workers",
      members: [{ subjectId: a }, { subjectId: b }], reason: "directed handoff" });
    expect(result.committed).toBe(true);
    projects.resolve(["/repo"]);
    const next = await pending;
    if (race === "before observer notification") expect(events[1]).toBe("read new");
    else expect(list).toHaveBeenCalledTimes(3); // Initial, blocked warm read, then full revalidation.
    expect(all().map(row => row.lease.controller?.controllerId)).toEqual(["new", "new"]);
    expect(owners(next.retained.snapshot)).toEqual(["new", "new"]);
    expect(owners(retained.snapshot)).toEqual(["old", "old"]);
    expect(next.reply).toMatchObject({ kind: "delta", upsert: [
      { record: { id: a } }, { record: { id: b } },
    ] });
    expect((await projection.read(next.retained.version, next.retained)).reply.kind).toBe("unchanged");
  });

/** Mirror fleet.snapshot's per-connection retained generation, with no server socket. */
function connection(projection: FleetProjection) {
  let retained: RetainedFleetProjection | undefined;
  const replies: string[] = [];
  const feed = new FleetSnapshotFeed({
    fleetProjection: true, onClose: () => () => {}, onFrame: () => () => {},
    request: async (method: string, params: { version?: string }) => {
      if (method !== "fleet.snapshot") return {};
      const result = await projection.read(params.version, retained);
      retained = result.retained;
      replies.push(result.reply.kind);
      return result.reply;
    },
  } as never);
  return { feed, replies };
}

it("lets a second feed refresh past a hung inventory and discards late results without a backlog", async () => {
  vi.useFakeTimers();
  const { registry } = fixture();
  const held = gate<FleetProjectionSnapshot["threads"]>();
  const inventory = vi.fn(async (): Promise<FleetProjectionSnapshot["threads"]> => [])
    .mockImplementationOnce(() => held.promise);
  const projects = vi.fn(async () => ["/current"]).mockResolvedValueOnce(["/obsolete"]);
  const projection = new FleetProjection({ registry, nativeAgents: { list: inventory },
    fleetProjects: { list: projects } } as unknown as BrokerServerOptions);
  const a = connection(projection), b = connection(projection);
  const refresh = (feed: FleetSnapshotFeed) => feed.refresh().then(() => "ok", () => "failed");
  try {
    const first = refresh(a.feed);
    await vi.advanceTimersByTimeAsync(1);
    expect(inventory).toHaveBeenCalledOnce();
    const second = refresh(b.feed);
    await vi.advanceTimersByTimeAsync(5_000);
    const retry = refresh(b.feed);
    await vi.advanceTimersByTimeAsync(5_000);
    const results = await Promise.all([first, second, retry]);
    const calls = inventory.mock.calls.length;
    a.feed.dispose(); b.feed.dispose();
    held.resolve([]);
    await vi.advanceTimersByTimeAsync(0);
    expect(results).toEqual(["ok", "ok", "ok"]);
    expect(a.feed.snapshot.nativeAgentNotice).toMatch(/pending/i);
    expect(a.feed.snapshot.projects).toEqual(["/obsolete"]);
    expect(b.feed.snapshot.nativeAgentNotice).toBeUndefined();
    expect(b.feed.snapshot.projects).toEqual(["/current"]);
    expect(inventory).toHaveBeenCalledTimes(calls);
    // Exactly two publications: managed rows with discovery pending, then the current view.
    expect((await projection.read()).reply.version).toBe(`${projection.epoch}:2`);
  } finally { held.resolve([]); a.feed.dispose(); b.feed.dispose(); }
});

it("coalesces later action fences into one fresh validation and bounds waiting requests", async () => {
  vi.useFakeTimers();
  const { registry } = fixture();
  const held = gate<string[]>();
  const projects = vi.fn(async () => ["/new"]).mockImplementationOnce(() => held.promise);
  const projection = new FleetProjection({ registry, fleetProjects: { list: projects } } as unknown as BrokerServerOptions);
  const first = projection.read();
  await vi.advanceTimersByTimeAsync(1);
  expect(projects).toHaveBeenCalledOnce();
  const burst = Promise.allSettled(Array.from({ length: 500 }, () => projection.read()));
  held.resolve(["/old"]);
  await first;
  const results = await burst;
  const accepted = results.flatMap(result => result.status === "fulfilled" ? [result.value] : []);
  expect(accepted.length).toBeGreaterThan(1);
  expect(accepted.length).toBeLessThanOrEqual(64);
  expect(accepted.every(row => row.retained.snapshot.projects?.[0] === "/new")).toBe(true);
  expect(projects).toHaveBeenCalledTimes(2);
  expect(vi.getTimerCount()).toBe(0);
});

it("bounds physical inventory work even across repeated client deadlines", async () => {
  vi.useFakeTimers();
  const { registry } = fixture(), held = gate<FleetProjectionSnapshot["threads"]>();
  const list = vi.fn(() => held.promise);
  const projection = new FleetProjection({ registry, nativeAgents: { list } } as unknown as BrokerServerOptions);
  const pending: FleetProjectionSnapshot[] = [];
  for (let i = 0; i < 10; i++) {
    void projection.read().then(result => pending.push(result.retained.snapshot), () => {});
    await vi.advanceTimersByTimeAsync(5_000);
  }
  held.resolve([]);
  await vi.advanceTimersByTimeAsync(0);
  expect(pending).toHaveLength(10);
  expect(pending.every(snapshot => snapshot.threads.length === 5 && snapshot.nativeAgentNotice?.includes("pending"))).toBe(true);
  expect(list.mock.calls.length).toBeLessThanOrEqual(2);
  expect(vi.getTimerCount()).toBe(0);
  expect((await projection.read()).reply.kind).toBe("full");
});

it("keeps only generation-matched native rows as unknown until discovery recovers", async () => {
  vi.useFakeTimers();
  const { registry, sessions, a, b } = fixture();
  const prior = [a, b].map(rootSessionId => ({
    record: { id: `native-${rootSessionId}` }, nativeAgent: { rootSessionId, rootGeneration: 1 },
    runtimePresence: "present", workerTruth: { state: "working", terminal: false, lastConfirmed: { state: "working" } },
  })) as unknown as FleetProjectionSnapshot["threads"];
  const held = gate<typeof prior>();
  const list = vi.fn(async () => prior);
  const projection = new FleetProjection({ registry, nativeAgents: { list } } as unknown as BrokerServerOptions);
  const { feed } = connection(projection);
  try {
    await feed.refresh();
    const original = feed.snapshot;
    list.mockImplementationOnce(() => held.promise);
    feed.start(() => {});
    await vi.advanceTimersByTimeAsync(2_001);
    sessions[0]!.name = "current";
    sessions[1]!.generation++;
    await vi.advanceTimersByTimeAsync(1_999);
    expect(feed.error).toBeUndefined();
    expect(feed.snapshot.nativeAgentNotice).toMatch(/pending/i);
    expect(feed.snapshot.threads[0]!.record.name).toBe("current");
    expect(feed.snapshot.threads.slice(5)).toMatchObject([{ record: { id: `native-${a}` }, runtimePresence: "unknown",
      workerTruth: { state: "unknown", terminal: false, lastConfirmed: { state: "working" } } }]);
    expect(original.threads[5]!.workerTruth?.state).toBe("working");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(feed.snapshot.nativeAgentNotice).toBeUndefined();
    expect(feed.snapshot.threads[5]!.workerTruth?.state).toBe("working");
    const recovered = feed.snapshot;
    held.resolve([]);
    await vi.advanceTimersByTimeAsync(0);
    await feed.refresh();
    expect(feed.snapshot).toBe(recovered);
  } finally { held.resolve([]); feed.dispose(); }
});

it("uses completed slow discovery only on a fresh compatible check and never across an action fence", async () => {
  vi.useFakeTimers();
  const { registry, sessions, a, b } = fixture();
  const list = vi.fn(async () => {
    await new Promise(resolve => setTimeout(resolve, 2_400));
    return [a, b].map(rootSessionId => ({ record: { id: `child-${rootSessionId}` },
      nativeAgent: { rootSessionId, rootGeneration: 1 } }));
  });
  const projection = new FleetProjection({ registry, nativeAgents: { list } } as unknown as BrokerServerOptions);
  const { feed } = connection(projection);
  try {
    const loading = feed.refresh();
    await vi.advanceTimersByTimeAsync(2_000);
    await loading;
    const pending = feed.snapshot;
    feed.start(() => {});
    await vi.advanceTimersByTimeAsync(401);
    expect(feed.snapshot).toBe(pending);
    sessions[1]!.generation++;
    await vi.advanceTimersByTimeAsync(1_599);
    expect(feed.snapshot.threads.slice(5).map(thread => thread.record.id)).toEqual([`child-${a}`]);
    expect(feed.snapshot.nativeAgentNotice).toBeUndefined();
    expect(list).toHaveBeenCalledOnce();
    feed.dispose();
    const next = projection.read();
    await vi.advanceTimersByTimeAsync(2_401);
    expect((await next).retained.snapshot.nativeAgentNotice).toMatch(/pending/i);
    list.mockResolvedValueOnce([]);
    const action = await projection.read();
    expect(list).toHaveBeenCalledTimes(3);
    expect(action.retained.snapshot.threads).toHaveLength(5);
    expect(action.retained.snapshot.nativeAgentNotice).toBeUndefined();
  } finally { feed.dispose(); }
});

it("keeps a hung project read counted when parallel binding validation fails", async () => {
  vi.useFakeTimers();
  const { registry } = fixture(), held = gate<string[]>();
  const list = vi.fn(() => held.promise);
  const projection = new FleetProjection({ registry, fleetProjects: { list },
    orchestratorBindings: { list: async () => { throw new Error("invalid bindings"); } },
  } as unknown as BrokerServerOptions);
  for (let i = 0; i < 8; i++) {
    const request = projection.read().catch(() => undefined);
    await vi.advanceTimersByTimeAsync(5_000);
    await request;
  }
  held.resolve([]);
  await vi.advanceTimersByTimeAsync(0);
  expect(list.mock.calls.length).toBeLessThanOrEqual(2);
});

it("shares an authoritative validation among compatible readers", async () => {
  const { registry } = fixture();
  const list = vi.fn(async () => []);
  const projection = new FleetProjection({ registry, nativeAgents: { list } } as unknown as BrokerServerOptions);
  const replies = await Promise.all(Array.from({ length: 16 }, () => projection.read()));
  expect(list).toHaveBeenCalledOnce();
  expect(replies.every(value => value.retained === replies[0]!.retained)).toBe(true);
});

it.each(["a warm poll at 1900ms", "a pending invalidation at 1950ms"])(
  "checks expired custody at two seconds despite %s", async scenario => {
    vi.useFakeTimers({ now: 0 });
    const { registry, a } = fixture();
    const service = await coordination({
      load: async () => ({ subjects: [], events: [], checkpoints: [], audits: [], liveness: [], handoffs: [], receipts: [] }),
      append: async () => {},
    }, [a], Date.now, 110);
    const projection = new FleetProjection({ registry, workerCoordination: service } as unknown as BrokerServerOptions, Date.now);
    const { feed, replies } = connection(projection);
    try {
      await feed.refresh();
      feed.start(() => {});
      await vi.advanceTimersByTimeAsync(1_800);
      expect(service.getSubject(a)?.lease.state).toBe("orphaned");
      feed.invalidate();
      await vi.advanceTimersByTimeAsync(100);
      expect(replies).toEqual(["full", "unchanged", "unchanged"]);
      expect(feed.snapshot.threads[0]?.coordination?.leaseHealth).toBe("active");
      await vi.advanceTimersByTimeAsync(50);
      if (scenario.startsWith("a pending")) feed.invalidate();
      await vi.advanceTimersByTimeAsync(50);
      expect(feed.snapshot.threads[0]?.coordination).toMatchObject({ leaseHealth: "orphaned", adoptable: true });
      expect(replies.at(-1)).toBe("delta");
      expect(feed.error).toBeUndefined();
      await vi.advanceTimersByTimeAsync(1_999);
      expect(replies).toHaveLength(4);
      await vi.advanceTimersByTimeAsync(1);
      expect(replies).toHaveLength(5);
    } finally { feed.dispose(); }
  });

it("restores canonical Strigoi identity immediately after an ordinary binding conflict is repaired", async () => {
  const store = new OrchestratorStore(await temporaryDirectory());
  const { registry, a: sessionId } = fixture();
  const initial = await store.strigoi.read(), scope = { kind: "fleet" as const };
  const activeBinding = { key: "resident:strigoi", kind: "resident" as const, sessionId, provider: "codex" as const,
    cwd: "/repo", sandbox: "read-only" as const, scope, grant: { subjectSessionId: sessionId, capabilities: ["thread.list" as const], scope },
    resident: { name: "strigoi" as const, incarnation: 1 }, createdAt: initial.updatedAt, updatedAt: initial.updatedAt };
  await store.strigoi.compareAndSwap(0, "activate", { ...initial, revision: 1, desired: "enabled", activeBinding,
    selection: { provider: "codex", model: "model", cwd: "/repo" }, incarnation: 1, activeGeneration: 1 });
  const { resident: _resident, ...ordinary } = activeBinding;
  await writeFile(store.path, JSON.stringify({ ...ordinary, key: "fleet", kind: "primary" }) + "\n");
  await expect(store.strigoi.read()).rejects.toMatchObject({ code: "STRIGOI_SESSION_CONFLICT", sessionId });
  const inspect = async () => ({ state: await store.strigoi.read(), readiness: "ready", adoption: "not-required" });
  const projection = new FleetProjection({ registry, orchestratorBindings: store,
    strigoi: { inspect } } as unknown as BrokerServerOptions, () => 0);
  const { retained } = await projection.read();
  expect(retained.snapshot.threads[0]?.strigoi).toBeUndefined();
  await writeFile(store.path, "");
  expect((await store.strigoi.read()).activeBinding?.sessionId).toBe(sessionId);
  const warm = await projection.read(retained.version, retained);
  expect(warm.reply).toMatchObject({ kind: "delta", upsert: [{ controllerId: expect.any(String),
    record: { name: "Strigoi #1" }, strigoi: { canonical: true } }] });
  expect(warm.retained.snapshot).toEqual((await projection.read()).retained.snapshot);
});
