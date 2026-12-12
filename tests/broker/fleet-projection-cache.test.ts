import { mkdtemp, rename, rm, unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, it, vi } from "vitest";
import { FleetProjection, type RetainedFleetProjection } from "../../src/broker/fleet-projection.js";
import type { BrokerServerOptions } from "../../src/broker/server/options.js";
import type { FleetProjectionSnapshot } from "../../src/domain/fleet-projection.js";

function fixture(directory?: string) {
  const sessions = Array.from({ length: 10 }, (_, index) => ({
    id: String(index), kind: index < 2 ? "orchestrator" : "worker", generation: 1, exitCode: null,
    name: `session ${index}`, childIds: [] as string[], latestPreview: "before", providerInstructions: "private",
  }));
  const time = { now: 0 };
  let notify = (_id: string) => {}, subject = notify, handoff = notify;
  const registry = {
    list: vi.fn(() => sessions),
    get: vi.fn((id: string) => sessions.find(s => s.id === id)),
    runtimePresence: vi.fn(() => "present"),
    workerTruth: vi.fn(() => ({ state: "working", detail: "active" })),
    onSessionUpdate: (listener: typeof notify) => { notify = listener; },
  };
  const ownership = { subjectId: "5", subjectKind: "worker", resources: { sessionId: "5" },
    lease: { state: "orphaned", tokenHash: "private" }, origin: {}, lifecycle: "running" };
  const workerCoordination = {
    listSubjects: vi.fn(() => [ownership]), getSubject: vi.fn(() => ownership),
    onSubjectChanged: (listener: typeof notify) => { subject = listener; },
    onHandoffCommitted: (listener: (input: unknown) => void) => {
      handoff = id => listener({ members: [{ subjectId: id }] });
    },
  };
  const binding = { key: "fleet", sessionId: "0" };
  const paths = { binding: join(directory ?? "", "bindings"), resident: join(directory ?? "", "resident"),
    projects: join(directory ?? "", "projects") };
  const orchestratorBindings = { list: vi.fn(async () => [binding]),
    ...(directory ? { path: paths.binding, strigoi: { path: paths.resident } } : {}) };
  const resident = { state: { activeBinding: { sessionId: "1" }, incarnation: 1, retainedSessionIds: ["1"] },
    adoption: "pending", readiness: "passive" };
  const strigoi = { inspect: vi.fn(async () => resident) };
  const projects = ["/one"];
  const fleetProjects = { list: vi.fn(async () => projects) };
  const native: FleetProjectionSnapshot["threads"] = [];
  const nativeAgents = { list: vi.fn(async () => native), notice: undefined as string | undefined };
  const options = { registry, workerCoordination, orchestratorBindings, strigoi, fleetProjects, nativeAgents,
    ...(directory ? { fleetPreferences: { path: paths.projects } } : {}) } as unknown as BrokerServerOptions;
  const projection = new FleetProjection(options, () => time.now);
  const poll = (base?: RetainedFleetProjection) => projection.read(base?.version, base);
  return { time, sessions, registry, projects, binding, resident, ownership, native, nativeAgents, paths,
    projection, poll, orchestratorBindings, strigoi, workerCoordination, fleetProjects,
    session: (id: string) => notify(id), subject: (id: string) => subject(id), handoff: (id: string) => handoff(id) };
}

it("does no row work on a warm poll and serializes just one changed row in an update burst", async () => {
  const f = fixture();
  const first = await f.poll();
  vi.clearAllMocks();
  const stringify = vi.spyOn(JSON, "stringify");
  const clone = vi.spyOn(globalThis, "structuredClone");
  try {
    const idle = await f.poll(first.retained);
    const noSerialization = stringify.mock.calls.length;
    expect(noSerialization).toBe(0);
    expect(idle.retained).toBe(first.retained);
    expect(idle.reply.kind).toBe("unchanged");
    expect(clone).not.toHaveBeenCalled();
    expect(f.registry.get).not.toHaveBeenCalled();
    f.sessions[3]!.childIds.push("child");
    for (let i = 0; i < 1000; i++) f.session("3");
    stringify.mockClear();
    const update = await f.poll(first.retained);
    const calls = [...stringify.mock.calls];
    expect(calls).toHaveLength(1);
    expect(calls[0]?.[0]).toMatchObject({ record: { id: "3" } });
    expect(update.reply).toMatchObject({ kind: "delta", baseVersion: first.reply.version,
      upsert: [{ record: { id: "3", childIds: ["child"] } }], remove: [] });
    expect(update.reply.version).toBe(`${f.projection.epoch}:2`);
    expect(first.retained.snapshot.threads[3]!.record.childIds).toEqual([]);
    expect(update.retained.snapshot.threads[4]).toBe(first.retained.snapshot.threads[4]);
    expect(update.retained.snapshot.threads[3]!.record.providerInstructions).toBeUndefined();
    expect(f.registry.get).toHaveBeenCalledExactlyOnceWith("3");
    expect(f.registry.workerTruth).toHaveBeenCalledExactlyOnceWith("3");
    for (const list of [f.registry.list, f.nativeAgents.list, f.orchestratorBindings.list,
      f.fleetProjects.list, f.workerCoordination.listSubjects, f.strigoi.inspect]) expect(list).not.toHaveBeenCalled();
    f.session("3");
    stringify.mockClear();
    await f.poll(update.retained);
    expect(stringify.mock.calls.length).toBe(0);
    f.time.now += 2_000;
    stringify.mockClear();
    await f.poll(update.retained);
    expect(stringify.mock.calls.length).toBe(0);
    expect(f.nativeAgents.list).toHaveBeenCalledOnce();
  } finally { stringify.mockRestore(); clone.mockRestore(); }
});

it("retains one delta for simultaneous clients, resyncs gaps and epochs and uses counts for bursts", async () => {
  const f = fixture();
  const { retained } = await f.poll();
  f.sessions[3]!.latestPreview = "new";
  f.session("3");
  const [a, b] = await Promise.all([f.poll(retained), f.poll(retained)]);
  expect(a.reply.kind).toBe("delta");
  expect(a.reply).toEqual(b.reply);
  f.sessions[3]!.latestPreview = "before";
  f.session("3");
  const reverted = await f.poll(a.retained);
  expect(reverted.reply.version).toBe(`${f.projection.epoch}:3`);
  expect((await f.poll(retained)).reply.kind).toBe("full");
  expect((await fixture().poll(a.retained)).reply.kind).toBe("full");
  for (const record of f.sessions) { record.latestPreview = "burst"; f.session(record.id); }
  expect((await f.poll(reverted.retained)).reply.kind).toBe("full");
});

it("updates changed custody from post-commit signals and rechecks quiet expiry on validation", async () => {
  const f = fixture();
  const first = await f.poll();
  f.ownership.lease.tokenHash = "different";
  f.subject("5");
  expect((await f.poll(first.retained)).reply.kind).toBe("unchanged");
  expect(f.workerCoordination.listSubjects).toHaveBeenCalledOnce();
  f.ownership.lease.state = "contested";
  f.handoff("5");
  const changed = await f.poll(first.retained);
  expect(changed.reply).toMatchObject({ kind: "delta", upsert: [{ coordination: { leaseHealth: "contested" } }] });
  expect(JSON.stringify(changed.reply)).not.toContain("tokenHash");
  // Only a visible custody change requires a fresh, atomic join across all members.
  expect(f.workerCoordination.listSubjects).toHaveBeenCalledTimes(2);
  f.ownership.lease.state = "expired";
  f.time.now += 2_000;
  expect((await f.poll(changed.retained)).reply).toMatchObject({ kind: "delta",
    upsert: [{ coordination: { leaseHealth: "expired" } }] });
});

it("detects journal creation, same-size replacement, truncation and deletion before fallback without trusting failed reads", async () => {
  const directory = await mkdtemp(join(tmpdir(), "fleet-stamps-"));
  try {
    const f = fixture(directory);
    const first = await f.poll();
    await writeFile(f.paths.binding, "one");
    f.binding.sessionId = "2";
    const rebound = await f.poll(first.retained);
    expect(rebound.reply).toMatchObject({ kind: "delta", upsert: expect.arrayContaining([
      expect.objectContaining({ record: expect.objectContaining({ id: "0" }) }),
      expect.objectContaining({ record: expect.objectContaining({ id: "2" }) }),
    ]) });
    expect(rebound.retained.snapshot.threads[0]!.controllerId).toBeUndefined();
    expect(rebound.retained.snapshot.threads[2]!.controllerId).toBeDefined();
    await writeFile(join(directory, "replacement"), "two");
    await rename(join(directory, "replacement"), f.paths.binding);
    f.binding.sessionId = "3";
    f.orchestratorBindings.list.mockRejectedValueOnce(new Error("invalid journal"));
    await expect(f.poll(rebound.retained)).rejects.toThrow("invalid journal");
    const retried = await f.poll(rebound.retained);
    expect(retried.retained.snapshot.threads[3]!.controllerId).toBeDefined();
    expect(retried.reply.version).toBe(`${f.projection.epoch}:3`);
    await writeFile(f.paths.resident, "resident");
    f.resident.state.incarnation++;
    const next = await f.poll(retried.retained);
    expect(next.reply).toMatchObject({ kind: "delta", upsert: [{ record: { name: "Strigoi #2" } }] });
    await writeFile(f.paths.resident, "");
    f.resident.readiness = "held";
    const held = await f.poll(next.retained);
    expect(held.reply).toMatchObject({ kind: "delta", upsert: [{ strigoi: { readiness: "held" } }] });
    await writeFile(f.paths.projects, "project");
    f.projects.push("/two");
    const added = await f.poll(held.retained);
    expect(added.reply).toMatchObject({ kind: "delta", projects: ["/one", "/two"], upsert: [] });
    await unlink(f.paths.projects);
    f.projects.pop();
    expect((await f.poll(added.retained)).reply).toMatchObject({ kind: "delta", projects: ["/one"] });
    expect(added.retained.snapshot.projects).toEqual(["/one", "/two"]);
    expect(f.nativeAgents.list).toHaveBeenCalledTimes(2);
  } finally { await rm(directory, { recursive: true, force: true }); }
});

it("fences stale native generations, removals and silent edits while metadata is loading", async () => {
  const f = fixture();
  f.native.push({ record: { id: "native" }, nativeAgent: { rootSessionId: "0", rootGeneration: 1 } } as never);
  const first = await f.poll();
  expect(first.retained.snapshot.threads.at(-1)?.record.id).toBe("native");
  f.time.now += 2_000;
  f.nativeAgents.list.mockImplementationOnce(async () => {
    f.sessions[0]!.generation++;
    f.session("0");
    f.sessions.pop();
    f.sessions[3]!.name = "silent rename";
    return f.native;
  });
  const result = await f.poll(first.retained);
  expect(result.reply).toMatchObject({ kind: "delta", remove: ["9", "native"], order: f.sessions.map(s => s.id),
    upsert: [{ record: { id: "0", generation: 2 } }, { record: { id: "3", name: "silent rename" } }] });
  f.sessions[4]!.name = "action";
  const resync = await f.poll();
  expect(resync.reply.kind).toBe("full");
  expect(resync.retained.snapshot.threads[4]?.record.name).toBe("action");
});

it("tracks truth and presence separately and preserves order-only and notice-only deltas", async () => {
  const f = fixture();
  const first = await f.poll();
  f.registry.workerTruth.mockReturnValueOnce({ state: "blocked-modal", detail: "operator input" });
  f.session("4");
  const modal = await f.poll(first.retained);
  expect(modal.reply).toMatchObject({ kind: "delta", upsert: [{ record: { id: "4" },
    workerTruth: { state: "blocked-modal" }, runtimePresence: "present" }] });
  f.registry.runtimePresence.mockReturnValueOnce("unknown");
  f.session("4");
  const unknown = await f.poll(modal.retained);
  expect(unknown.reply).toMatchObject({ kind: "delta", upsert: [{ runtimePresence: "unknown" }] });
  f.session("4");
  const active = await f.poll(unknown.retained);
  f.sessions.reverse();
  f.time.now += 2_000;
  const order = await f.poll(active.retained);
  expect(order.reply).toMatchObject({ kind: "delta", order: f.sessions.map(s => s.id), upsert: [], remove: [] });
  f.nativeAgents.notice = "Unavailable";
  f.time.now += 2_000;
  const notice = await f.poll(order.retained);
  expect(notice.reply).toMatchObject({ kind: "delta", nativeAgentNotice: "Unavailable", upsert: [], remove: [] });
  f.nativeAgents.notice = undefined;
  f.time.now += 2_000;
  const cleared = await f.poll(notice.retained);
  expect(cleared.reply).toMatchObject({ kind: "delta", nativeAgentNotice: null, upsert: [], remove: [] });
});
