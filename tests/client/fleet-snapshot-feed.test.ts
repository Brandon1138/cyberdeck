import { EventEmitter } from "node:events";
import { afterEach, expect, it, vi } from "vitest";
import { FleetSnapshotFeed } from "../../src/client/fleet/snapshot-feed.js";
import { runFleet } from "../../src/client/fleet/runtime.js";
import type { SessionRecord } from "../../src/domain/session.js";
import type { ServerFrame } from "../../src/broker/protocol/frames.js";
import { threadStatus } from "../../src/client/fleet/transport.js";

const record = { id: "11111111-1111-4111-8111-111111111111", provider: "claude", cwd: "/repo", detached: true,
  sandbox: "read-only", kind: "worker", createdAt: "2026-10-07T00:00:00.000Z", updatedAt: "2026-10-07T00:00:00.000Z",
  executionState: "active", attachmentState: "detached", pid: 1, exitCode: null, childIds: [] } as SessionRecord;
function transport(version = "epoch:1") {
  const frames = new Set<(frame: ServerFrame) => void>(), closes = new Set<() => void>();
  let closed = false;
  return {
    fleetProjection: true,
    request: vi.fn(async (method: string): Promise<unknown> => {
      if (closed) throw Object.assign(new Error("Broker connection is closed"), { code: "BROKER_DISCONNECTED" });
      if (method === "fleet.snapshot") return { kind: "full", version, snapshot: { threads: [{ record }] } };
      if (method === "fleet.preferences" || method === "fleet.folderDispositions") return {};
      if (method === "fleet.nvimLayout") return false;
      if (method === "fleet.subscribe" || method === "fleet.unsubscribe") return {};
      throw Object.assign(new Error(method), { code: "METHOD_NOT_FOUND" });
    }),
    onFrame: (fn: (frame: ServerFrame) => void) => { frames.add(fn); return () => { frames.delete(fn); }; },
    onClose: (fn: () => void) => { closes.add(fn); return () => { closes.delete(fn); }; },
    sendFrame: vi.fn(), close: vi.fn(),
    invalidate: () => { for (const fn of frames) fn({ type: "fleet-invalidated" }); },
    disconnect: () => { closed = true; for (const fn of closes) fn(); },
    disconnectSilently: () => { closed = true; },
  };
}
afterEach(() => { vi.useRealTimers(); });

it("coalesces a hung legacy transport across refresh deadlines and clears observation timers on disposal", async () => {
  vi.useFakeTimers();
  const client = transport();
  client.request.mockImplementation(async (method: string) => {
    if (method === "fleet.snapshot") throw Object.assign(new Error("old broker"), { code: "METHOD_NOT_FOUND" });
    if (method === "session.list") return new Promise(() => {});
    return {};
  });
  const feed = new FleetSnapshotFeed(client as never);
  const first = expect(feed.refresh()).rejects.toMatchObject({ code: "CONTROL_PLANE_TIMEOUT" });
  await vi.advanceTimersByTimeAsync(5_000); await first;
  const second = expect(feed.refresh()).rejects.toMatchObject({ code: "CONTROL_PLANE_TIMEOUT" });
  await vi.advanceTimersByTimeAsync(5_000); await second;
  expect(client.request.mock.calls.filter(([method]) => method === "session.list")).toHaveLength(1);
  const third = expect(feed.refresh()).rejects.toMatchObject({ code: "CONTROL_PLANE_CANCELLED" });
  feed.dispose(); await third;
  expect(vi.getTimerCount()).toBe(0);
});

it("uses the expiring RPC path for legacy reads", async () => {
  const client = transport();
  const bounded = Object.assign(client, { fleetProjection: false, requestWithDeadline: vi.fn(async (method: string) => method === "strigoi.inspect" ? undefined : []) });
  const feed = new FleetSnapshotFeed(bounded as never);
  await feed.refresh();
  expect(bounded.requestWithDeadline).toHaveBeenCalledWith("session.list", {}, expect.any(Number));
  expect(bounded.request).not.toHaveBeenCalled();
  feed.dispose();
});

it("never applies retained legacy work from a timed-out generation over a newer action snapshot", async () => {
  vi.useFakeTimers();
  const client = Object.assign(transport(), { fleetProjection: false });
  let finish!: (value: unknown) => void;
  client.request.mockImplementation(async (method: string) => method === "session.list"
    ? new Promise(resolve => { finish = resolve; }) : []);
  const feed = new FleetSnapshotFeed(client as never);
  const expired = expect(feed.refresh()).rejects.toMatchObject({ code: "CONTROL_PLANE_TIMEOUT" });
  await vi.advanceTimersByTimeAsync(5_000); await expired;
  const latest = { threads: [{ record: { ...record, name: "newer action" } }] };
  feed.resync(latest);
  const retry = expect(feed.refresh()).rejects.toThrow("Expired Fleet response discarded");
  finish([{ ...record, name: "obsolete response" }]);
  await retry;
  expect(feed.snapshot).toEqual(latest);
  feed.dispose();
});

it("marks held modal data stale, bounds the refresh and fences a late reply after activity recovers", async () => {
  vi.useFakeTimers();
  const client = transport(), feed = new FleetSnapshotFeed(client as never);
  const thread = (state: "blocked-modal" | "working" | "idle") => ({ record, workerTruth: {
    state, terminal: false, completedTurns: 1, canonicalTurns: 1, pendingInstructions: 0,
    composerOccupied: false, modalOpen: state === "blocked-modal", detail: state,
  } });
  client.request.mockImplementationOnce(async () => ({ kind: "full", version: "epoch:1",
    snapshot: { threads: [thread("blocked-modal")] } }));
  await feed.refresh();
  expect(threadStatus(feed.snapshot.threads[0]!)).toBe("Needs you");
  let finish!: (value: unknown) => void;
  client.request.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  const held = expect(feed.refresh()).rejects.toMatchObject({ code: "CONTROL_PLANE_TIMEOUT" });
  await vi.advanceTimersByTimeAsync(2_000);
  expect(feed.error).toContain("stale (2s old)");
  await vi.advanceTimersByTimeAsync(3_000);
  await held;
  client.request.mockImplementationOnce(async () => ({ kind: "full", version: "epoch:2",
    snapshot: { threads: [thread("working")] } }));
  await feed.refresh();
  expect(threadStatus(feed.snapshot.threads[0]!)).toBe("Working");
  finish({ kind: "full", version: "epoch:old", snapshot: { threads: [thread("blocked-modal")] } });
  await vi.advanceTimersByTimeAsync(0);
  expect(threadStatus(feed.snapshot.threads[0]!)).toBe("Working");
  expect(feed.error).toBeUndefined();
  client.request.mockImplementationOnce(async () => ({ kind: "full", version: "epoch:3",
    snapshot: { threads: [thread("idle")] } }));
  await feed.refresh();
  expect(threadStatus(feed.snapshot.threads[0]!)).toBe("Idle");
  feed.dispose();
});

it("applies truth-only deltas without stale attention or per-session truth requests", async () => {
  const client = transport(), feed = new FleetSnapshotFeed(client as never);
  const truth = { state: "idle", terminal: false, completedTurns: 1, canonicalTurns: 1,
    pendingInstructions: 0, composerOccupied: false, modalOpen: false, detail: "Idle after one turn" };
  client.request.mockImplementationOnce(async () => ({ kind: "full", version: "epoch:1",
    snapshot: { threads: [{ record, workerTruth: truth }] } }));
  try {
    await feed.refresh();
    expect(threadStatus(feed.snapshot.threads[0]!)).toBe("Idle");
    client.request.mockImplementationOnce(async () => ({ kind: "delta", version: "epoch:2", baseVersion: "epoch:1",
      upsert: [{ record, workerTruth: { ...truth, state: "blocked-composer", composerOccupied: true,
        detail: "Rendered but not submitted" } }], remove: [] }));
    await feed.refresh();
    expect(threadStatus(feed.snapshot.threads[0]!)).toBe("Idle");
    expect(feed.snapshot.threads[0]?.workerTruth?.detail).toBe("Rendered but not submitted");
    expect(client.request.mock.calls.map(([method]) => method)).toEqual(["fleet.snapshot", "fleet.snapshot"]);
  } finally { feed.dispose(); }
});

it("coalesces bursts, resyncs version gaps and reconnects with a full snapshot", async () => {
  vi.useFakeTimers();
  const first = transport(), replacement = transport("new-epoch:1");
  const feed = new FleetSnapshotFeed(first as never), connected = vi.fn();
  await feed.refresh();
  feed.start(vi.fn(), { reconnect: async () => replacement as never, connected });
  await vi.advanceTimersByTimeAsync(200);
  first.request.mockClear();
  for (let index = 0; index < 1000; index++) first.invalidate();
  await vi.advanceTimersByTimeAsync(100);
  expect(first.request.mock.calls.filter(([method]) => method === "fleet.snapshot")).toHaveLength(1);
  first.request.mockImplementationOnce(async () => ({ kind: "delta", baseVersion: "gap", version: "epoch:2", upsert: [], remove: [] }));
  await feed.refresh();
  await vi.advanceTimersByTimeAsync(100);
  expect(first.request).toHaveBeenLastCalledWith("fleet.snapshot", { version: undefined });
  first.disconnect();
  expect(feed.error).toContain("cached Fleet");
  await vi.advanceTimersByTimeAsync(200);
  expect(connected).toHaveBeenCalledWith(replacement);
  expect(replacement.request).toHaveBeenCalledWith("fleet.snapshot", { version: undefined });
  expect(feed.error).toBeUndefined();
  feed.dispose();
  expect(vi.getTimerCount()).toBe(0);
});

it("reconnects when closure occurs after the first snapshot but before start installs subscription listeners", async () => {
  vi.useFakeTimers();
  const first = transport(), replacement = transport("replacement:1"), reconnect = vi.fn(async () => replacement as never);
  const closed = vi.fn(), feed = new FleetSnapshotFeed(first as never);
  try {
    await feed.refresh();
    first.disconnect();
    feed.start(vi.fn(), { reconnect, closed });
    await vi.advanceTimersByTimeAsync(200);
    expect(reconnect).toHaveBeenCalledOnce();
    expect(closed).not.toHaveBeenCalled();
    expect(replacement.request).toHaveBeenCalledWith("fleet.snapshot", { version: undefined });
    expect(feed.error).toBeUndefined();
  } finally { feed.dispose(); }
});

it.each(["collection", "subscription"])("reconnects on BROKER_DISCONNECTED from %s even without a close notification", async (source) => {
  vi.useFakeTimers();
  const first = transport(), replacement = transport("replacement:1"), reconnect = vi.fn(async () => replacement as never);
  const feed = new FleetSnapshotFeed(first as never);
  try {
    await feed.refresh();
    if (source === "subscription") first.disconnectSilently();
    feed.start(vi.fn(), { reconnect });
    await vi.advanceTimersByTimeAsync(200);
    if (source === "collection") {
      first.disconnectSilently();
      await expect(feed.refresh()).rejects.toMatchObject({ code: "BROKER_DISCONNECTED" });
      await vi.advanceTimersByTimeAsync(200);
    }
    expect(reconnect).toHaveBeenCalledOnce();
    expect(replacement.request).toHaveBeenCalledWith("fleet.snapshot", { version: undefined });
    expect(feed.error).toBeUndefined();
  } finally { feed.dispose(); }
});

it("reconnects runFleet when the broker closes while initial preferences are loading", async () => {
  vi.useFakeTimers();
  class Input extends EventEmitter { isTTY = true; setRawMode() {} }
  const first = transport(), replacement = transport("replacement:1"), signals = new EventEmitter();
  const request = first.request.getMockImplementation()!;
  first.request.mockImplementation(async (method) => {
    if (method === "fleet.preferences") { first.disconnect(); return {}; }
    return request(method);
  });
  const reconnectTransport = vi.fn(async () => replacement as never);
  const running = runFleet(first as never, new Input(), { isTTY: false, columns: 86, rows: 24, write: vi.fn() }, signals, { reconnectTransport });
  try {
    await vi.advanceTimersByTimeAsync(200);
    expect(reconnectTransport).toHaveBeenCalledOnce();
    expect(replacement.request).toHaveBeenCalledWith("fleet.snapshot", { version: undefined });
  } finally { signals.emit("SIGTERM"); await running; }
  expect(vi.getTimerCount()).toBe(0);
});

it("keeps one request in flight and one follow-up when updates arrive during a slow refresh", async () => {
  vi.useFakeTimers();
  const client = transport(), feed = new FleetSnapshotFeed(client as never);
  await feed.refresh(); feed.start(vi.fn()); await vi.advanceTimersByTimeAsync(200);
  client.request.mockClear();
  let finish: (value: unknown) => void = () => {};
  client.request.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
  const slow = feed.refresh();
  for (let index = 0; index < 1000; index++) client.invalidate();
  await vi.advanceTimersByTimeAsync(1000);
  expect(client.request.mock.calls.filter(([method]) => method === "fleet.snapshot")).toHaveLength(1);
  finish({ kind: "unchanged", version: "epoch:1" }); await slow;
  await vi.advanceTimersByTimeAsync(100);
  expect(client.request.mock.calls.filter(([method]) => method === "fleet.snapshot")).toHaveLength(2);
  feed.dispose();
});

it("applies insertion, removal, and explicit order deltas without leaving a version-matched stale row", async () => {
  const client = transport(), feed = new FleetSnapshotFeed(client as never);
  await feed.refresh();
  const second = { ...record, id: "22222222-2222-4222-8222-222222222222" };
  client.request.mockImplementationOnce(async () => ({ kind: "delta", baseVersion: "epoch:1", version: "epoch:2",
    upsert: [{ record: second }], remove: [], order: [second.id, record.id] }));
  await feed.refresh();
  expect(feed.snapshot.threads.map((thread) => thread.record.id)).toEqual([second.id, record.id]);
  client.request.mockImplementationOnce(async () => ({ kind: "delta", baseVersion: "epoch:2", version: "epoch:3",
    upsert: [], remove: [record.id], order: [second.id] }));
  await feed.refresh();
  expect(feed.snapshot.threads.map((thread) => thread.record.id)).toEqual([second.id]);
  feed.dispose();
});

it("fences a refresh response started before an action and fully resyncs the action snapshot", async () => {
  vi.useFakeTimers();
  const client = transport(), feed = new FleetSnapshotFeed(client as never);
  await feed.refresh(); feed.start(vi.fn()); await vi.advanceTimersByTimeAsync(200);
  let finish: (value: unknown) => void = () => {};
  client.request.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
  const slow = feed.refresh(), latest = { threads: [{ record: { ...record, name: "action result" } }] };
  feed.resync(latest);
  finish({ kind: "full", version: "epoch:old", snapshot: { threads: [{ record }] } });
  await slow;
  expect(feed.snapshot).toEqual(latest);
  client.request.mockImplementationOnce(async () => ({ kind: "full", version: "epoch:new", snapshot: latest }));
  await vi.advanceTimersByTimeAsync(100);
  expect(client.request).toHaveBeenLastCalledWith("fleet.snapshot", { version: undefined });
  expect(feed.snapshot).toEqual(latest);
  feed.dispose();
});

it("renders keyboard and resize wakeups from cached data and periodically resyncs missed events", async () => {
  vi.useFakeTimers();
  class Input extends EventEmitter { isTTY = true; setRawMode() {} }
  const client = transport(), input = new Input(), signals = new EventEmitter();
  const output = { isTTY: false, columns: 86, rows: 24, write: vi.fn() };
  const running = runFleet(client as never, input, output, signals);
  await vi.advanceTimersByTimeAsync(200);
  const count = () => client.request.mock.calls.filter(([method]) => method === "fleet.snapshot").length;
  const before = count();
  for (let index = 0; index < 20; index++) { input.emit("data", "漢"); signals.emit("SIGWINCH"); await vi.advanceTimersByTimeAsync(0); }
  expect(count()).toBe(before);
  expect(output.write.mock.calls.some(([value]) => String(value).includes("漢"))).toBe(true);
  await vi.advanceTimersByTimeAsync(2200);
  expect(count()).toBeGreaterThan(before);
  signals.emit("SIGTERM"); await running;
  expect(vi.getTimerCount()).toBe(0);
});

it("validates compact snapshots every two seconds without waking the display until data or health changes", async () => {
  vi.useFakeTimers();
  const client = transport(), feed = new FleetSnapshotFeed(client as never), notify = vi.fn();
  await feed.refresh();
  const snapshot = feed.snapshot;
  const request = client.request.getMockImplementation()!;
  client.request.mockImplementation(async method => method === "fleet.snapshot"
    ? { kind: "unchanged", version: "epoch:1" } : request(method));
  try {
    feed.start(notify);
    await vi.advanceTimersByTimeAsync(100);
    client.request.mockClear();
    await vi.advanceTimersByTimeAsync(1999);
    expect(client.request).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(client.request).toHaveBeenCalledExactlyOnceWith("fleet.snapshot", { version: "epoch:1" });
    expect(feed.snapshot).toBe(snapshot);
    expect(notify).not.toHaveBeenCalled();
    client.request.mockRejectedValueOnce(new Error("unavailable"));
    await expect(feed.refresh()).rejects.toThrow("unavailable");
    expect(notify).toHaveBeenCalledOnce();
    await feed.refresh();
    expect(feed.error).toBeUndefined();
    expect(notify).toHaveBeenCalledTimes(2);
  } finally { feed.dispose(); }
  expect(vi.getTimerCount()).toBe(0);
});

it("keeps the existing validation deadline when a warm reply spends time in transit", async () => {
  vi.useFakeTimers();
  const client = transport(), feed = new FleetSnapshotFeed(client as never);
  client.request.mockResolvedValueOnce({ kind: "full", snapshot: { threads: [{ record }] }, version: "epoch:1", validateInMs: 2_000 });
  try {
    await feed.refresh();
    const request = client.request.getMockImplementation()!;
    client.request.mockImplementation(async method => {
      if (method !== "fleet.snapshot") return request(method);
      const remaining = 2_000 - performance.now();
      if (remaining > 0) await new Promise(resolve => setTimeout(resolve, 50));
      return { kind: "unchanged", version: "epoch:1", validateInMs: remaining || 2_000 };
    });
    feed.start(vi.fn());
    await vi.advanceTimersByTimeAsync(1_999);
    client.request.mockClear();
    await vi.advanceTimersByTimeAsync(1);
    expect(client.request).toHaveBeenCalledExactlyOnceWith("fleet.snapshot", { version: "epoch:1" });
  } finally { feed.dispose(); }
});

it("coalesces version-gap retries even when the previous validation deadline has elapsed", async () => {
  vi.useFakeTimers();
  const client = transport(), feed = new FleetSnapshotFeed(client as never);
  client.request.mockResolvedValueOnce({ kind: "full", snapshot: { threads: [{ record }] }, version: "epoch:1", validateInMs: 2_000 });
  try {
    await feed.refresh();
    const request = client.request.getMockImplementation()!;
    client.request.mockImplementation(async method => method !== "fleet.snapshot" ? request(method)
      : performance.now() < 2_000 ? { kind: "unchanged", version: "epoch:1", validateInMs: 1_900 }
      : { kind: "delta", baseVersion: "gap", version: "epoch:3", upsert: [], remove: [] });
    feed.start(vi.fn());
    await vi.advanceTimersByTimeAsync(2_000);
    client.request.mockClear();
    await vi.advanceTimersByTimeAsync(100);
    expect(client.request).toHaveBeenCalledExactlyOnceWith("fleet.snapshot", { version: undefined });
  } finally { feed.dispose(); }
});

it("retains unchanged row identities, reindexes after reorder and rejects invalid order atomically", async () => {
  const client = transport(), feed = new FleetSnapshotFeed(client as never);
  const a = { record }, b = { record: { ...record, id: "b" } };
  client.request.mockResolvedValueOnce({ kind: "full", snapshot: { threads: [a, b] }, version: "1" });
  try {
    await feed.refresh();
    const update = async (version: number, order?: string[]) => {
      client.request.mockResolvedValueOnce({ kind: "delta", baseVersion: String(version - 1), version: String(version),
        upsert: [{ record: { ...b.record, name: String(version) } }], remove: [], order });
      await feed.refresh();
    };
    const first = feed.snapshot;
    await update(2);
    expect(first.threads[1]).toBe(b);
    expect(feed.snapshot.threads[0]).toBe(a);
    await update(3, ["b", record.id]);
    await update(4);
    expect(feed.snapshot.threads[0]?.record.name).toBe("4");
    expect(feed.snapshot.threads[1]).toBe(a);
    const previous = feed.snapshot;
    await update(5, ["b", "b"]);
    expect(feed.snapshot).toBe(previous);
    await feed.refresh();
    expect(client.request).toHaveBeenLastCalledWith("fleet.snapshot", { version: undefined });
  } finally { feed.dispose(); }
});
