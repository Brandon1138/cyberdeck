import { randomUUID } from "node:crypto";
import { mkdtemp, open, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { BrokerRuntimeConfigSchema } from "../../../src/config.js";
import type { ExecutionRecord } from "../../../src/domain/worker-execution.js";
import type { SessionRecord } from "../../../src/domain/session.js";
import { WorkerExecutionService } from "../../../src/orchestration/worker-execution-service.js";
import * as privateFiles from "../../../src/persistence/private-files.js";
import { WorkerExecutionStore } from "../../../src/persistence/worker-execution-store.js";
import { WorkerGateway } from "../../../src/broker/worker-gateway.js";
import { WorkerEgressProxy } from "../../../src/runtime/execution/worker-egress-proxy.js";
import { OrbStackExecutor } from "../../../src/runtime/execution/orbstack-executor.js";
import { brokerExecutionRuntime } from "../../../src/runtime/execution/broker-execution-runtime.js";

let root: string, store: WorkerExecutionStore;
const now = Date.parse("2026-12-12T10:00:00Z");
const iso = (offset: number) => new Date(now + offset).toISOString();
beforeEach(async () => {
  root = await mkdtemp(join(tmpdir(), "execution-sweep-"));
  store = await WorkerExecutionStore.open(root);
  vi.useFakeTimers({ now });
});
afterEach(async () => {
  vi.restoreAllMocks();
  vi.useRealTimers();
  await rm(root, { recursive: true, force: true });
});

function record(offset = 0, executor: "host" | "orbstack-container" = "orbstack-container"): ExecutionRecord {
  const sessionId = randomUUID();
  return { schemaVersion: 1, phase: "running", updatedAt: iso(0), attemptDeadline: iso(offset),
    ref: { brokerId: store.brokerId, sessionId, workerId: sessionId, executionId: randomUUID(),
      executor, generation: 1, workspaceId: "/fixture" }, request: { executor, profile: "ordinary" } };
}

async function runtime(configured = true, lookupSession: (id: string) => SessionRecord | undefined = () => undefined) {
  vi.spyOn(WorkerExecutionStore, "open").mockResolvedValue(store);
  for (const prototype of [WorkerGateway.prototype, WorkerEgressProxy.prototype]) {
    vi.spyOn(prototype, "listen").mockResolvedValue(1234);
    vi.spyOn(prototype, "close").mockResolvedValue(undefined);
  }
  return brokerExecutionRuntime({ stateDirectory: root, adapters: {}, lookupSession,
    activity: { append: vi.fn().mockRejectedValue(new Error("offline")), read: vi.fn(), health: vi.fn() },
    submitEvent: vi.fn(), config: BrokerRuntimeConfigSchema.parse(configured ? {
      containerRuntime: { endpoint: "unix:///fixture", image: "sha256:" + "a".repeat(64) },
    } : {}),
  });
}

it.each([false, true])("does no periodic work for host history (configured=%s)", async (configured) => {
  const frames = Array.from({ length: 303 }, () => JSON.stringify(record(0, "host")));
  await writeFile(join(root, "worker-executions.jsonl"), frames.join("\n") + "\n");
  store = await WorkerExecutionStore.open(root);
  const broker = await runtime(configured);
  const clone = vi.spyOn(globalThis, "structuredClone");
  const list = vi.spyOn(store, "list");
  expect(vi.getTimerCount()).toBe(0);
  await vi.advanceTimersByTimeAsync(120_000);
  await broker.executions.expireAttempts();
  expect(clone).toHaveBeenCalledTimes(0);
  expect(list).not.toHaveBeenCalled();
  expect(broker.health().records).toHaveLength(303);
  expect(list).toHaveBeenCalledTimes(1);
  expect(clone).toHaveBeenCalledTimes(303);
  await broker.close();
});

it("leaves container history alone without a configured backend", async () => {
  await store.put(record());
  await store.put({ ...record(), phase: "failed", cleanupEligibleAt: iso(0) });
  const broker = await runtime(false);
  expect(vi.getTimerCount()).toBe(0);
  await broker.close();
});

it("replays latest deadlines and publishes nothing from a failed sync", async () => {
  const first = record(), second = record(200);
  await store.put(first);
  await store.put(second);
  await store.put({ ...first, phase: "failed", failure: "prepare" });
  store = await WorkerExecutionStore.open(root);
  expect(store.nextDeadline("timeout")).toBe(now + 200);
  expect(store.nextDeadline("cleanup")).toBe(now + 86400000);
  const handle = await open(join(root, "worker-executions.jsonl"), "r");
  const prototype = Object.getPrototypeOf(handle);
  await handle.close();
  vi.spyOn(prototype, "sync").mockRejectedValueOnce(new Error("sync failed"));
  store.onDeadlineChange = vi.fn();
  await expect(store.put({ ...second, phase: "stopped" })).rejects.toThrow("sync failed");
  expect(store.onDeadlineChange).not.toHaveBeenCalled();
  expect([...store.due("timeout", now + 200)]).toEqual([second]);
  await expect(store.put(second)).rejects.toThrow("EXECUTION_STORE_UNCERTAIN");
});

it("skips replaced generations and renewed attempts while another stop awaits", async () => {
  const first = record(), second = record(), third = record();
  for (const item of [first, second, third]) await store.put(item);
  const stop = vi.fn(async () => {
    await store.put({ ...second, ref: { ...second.ref, generation: 2 } });
    await store.put({ ...third, attemptDeadline: iso(500) });
    return { ref: first.ref, state: "stopped" as const };
  });
  const service = new WorkerExecutionService(store, { "orbstack-container": { stop } as unknown as OrbStackExecutor });
  await service.expireAttempts();
  expect(stop).toHaveBeenCalledTimes(1);
  expect([...store.due("timeout", now)].map(item => item.ref.generation)).toEqual([2]);
});

it("rearms on renewal, handles clock jumps and retries failed stops without spinning", async () => {
  const broker = await runtime();
  const sweep = vi.spyOn(broker.executions, "expireAttempts");
  const stop = vi.spyOn(OrbStackExecutor.prototype, "stop").mockRejectedValueOnce(new Error("offline"))
    .mockImplementation(async ref => ({ ref, state: "stopped" }));
  const item = record(100);
  await store.put(item);
  await broker.executions.renewAttempt(item.ref.sessionId, iso(5000));
  await vi.advanceTimersByTimeAsync(100);
  expect(sweep).not.toHaveBeenCalled();
  vi.setSystemTime(now + 3600000);
  await vi.advanceTimersByTimeAsync(60000);
  await sweep.mock.results[0]!.value;
  expect(stop).toHaveBeenCalledTimes(1);
  vi.setSystemTime(now + 3598000);
  await vi.advanceTimersByTimeAsync(1000);
  expect(stop).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(1000);
  await sweep.mock.results.at(-1)!.value;
  expect(stop).toHaveBeenCalledTimes(2);
  expect(store.get(item.ref.sessionId)?.phase).toBe("stopped");
  expect(vi.getTimerCount()).toBe(0);
  await broker.close();
});

it.each([1, 2])("retries after a fallback journal open fails on stop %i", async failedStop => {
  const reopen = WorkerExecutionStore.open;
  const broker = await runtime();
  const sweep = vi.spyOn(broker.executions, "expireAttempts");
  const append = vi.spyOn(privateFiles, "openPrivateAppendFile");
  let attempts = 0;
  const stop = vi.spyOn(OrbStackExecutor.prototype, "stop").mockImplementation(async ref => {
    if (++attempts === failedStop) {
      append.mockRejectedValueOnce(Object.assign(new Error("EMFILE"), { code: "EMFILE" }));
    }
    if (attempts <= failedStop) throw new Error("offline");
    return { ref, state: "stopped" };
  });
  const item = record();
  await store.put(item);
  if (failedStop === 2) {
    await vi.advanceTimersByTimeAsync(0);
    await sweep.mock.results[0]!.value;
    expect(store.get(item.ref.sessionId)).toMatchObject({ phase: "failed", cleanupFailed: true });
  }
  await vi.advanceTimersByTimeAsync(failedStop === 1 ? 0 : 1000);
  await expect(sweep.mock.results.at(-1)!.value).rejects.toThrow("EMFILE");
  expect(store.get(item.ref.sessionId)).toMatchObject({ phase: "stopping", failure: "timeout" });
  await store.put(record(0, "host")); // A pre-write open error leaves the store usable.
  const replay = await reopen(root);
  expect([...replay.due("timeout")]).toEqual([store.get(item.ref.sessionId)]);
  await vi.advanceTimersByTimeAsync(999);
  expect(stop).toHaveBeenCalledTimes(failedStop);
  expect(vi.getTimerCount()).toBe(1);
  await vi.advanceTimersByTimeAsync(1);
  await sweep.mock.results[failedStop]!.value;
  expect(stop).toHaveBeenCalledTimes(failedStop + 1);
  expect(store.get(item.ref.sessionId)?.phase).toBe("stopped");
  expect(vi.getTimerCount()).toBe(0);
  await broker.close();
});

it("keeps the original retry time across five unrelated renewals", async () => {
  const broker = await runtime();
  const sweep = vi.spyOn(broker.executions, "expireAttempts");
  const stop = vi.spyOn(OrbStackExecutor.prototype, "stop").mockRejectedValue(new Error("offline"));
  const overdue = record(), later = record(5000);
  await store.put(later);
  await store.put(overdue);
  await vi.advanceTimersByTimeAsync(0);
  await sweep.mock.results[0]!.value;
  for (let i = 1; i <= 5; i++) {
    await vi.advanceTimersByTimeAsync(50);
    expect(await broker.executions.renewAttempt(later.ref.sessionId, iso(5000 + i))).toBe("renewed");
    await vi.advanceTimersByTimeAsync(1);
    await sweep.mock.results.at(-1)!.value;
  }
  expect(stop).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(744);
  expect(sweep).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(1);
  await sweep.mock.results[1]!.value;
  expect(stop).toHaveBeenCalledTimes(2);
  await broker.close();
});

it("stops a newly due worker during another worker's retry delay", async () => {
  const broker = await runtime();
  const sweep = vi.spyOn(broker.executions, "expireAttempts");
  const stop = vi.spyOn(OrbStackExecutor.prototype, "stop").mockRejectedValueOnce(new Error("offline"))
    .mockImplementation(async ref => ({ ref, state: "stopped" }));
  const overdue = record(), earlier = record(250);
  await store.put(overdue);
  await vi.advanceTimersByTimeAsync(0);
  await sweep.mock.results[0]!.value;
  await store.put(earlier);
  await vi.advanceTimersByTimeAsync(249);
  expect(sweep).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(1);
  await sweep.mock.results[1]!.value;
  expect(stop.mock.calls.map(([ref]) => ref)).toEqual([overdue.ref, earlier.ref]);
  await vi.advanceTimersByTimeAsync(750);
  await sweep.mock.results[2]!.value;
  expect(stop).toHaveBeenLastCalledWith(overdue.ref, false);
  expect(vi.getTimerCount()).toBe(0);
  await broker.close();
});

it("keeps backoff across a wall clock jump but releases a replacement at the same deadline", async () => {
  const broker = await runtime();
  const sweep = vi.spyOn(broker.executions, "expireAttempts");
  const stop = vi.spyOn(OrbStackExecutor.prototype, "stop").mockRejectedValueOnce(new Error("offline"))
    .mockImplementation(async ref => ({ ref, state: "stopped" }));
  const item = record();
  await store.put(item);
  await vi.advanceTimersByTimeAsync(0);
  await sweep.mock.results[0]!.value;
  vi.setSystemTime(now + 60_000);
  await store.put(record(120_000));
  await vi.advanceTimersByTimeAsync(100);
  expect(sweep).toHaveBeenCalledTimes(1);
  const replacement = { ...item, ref: { ...item.ref, generation: 2 } };
  await store.put(replacement);
  await vi.advanceTimersByTimeAsync(0);
  await sweep.mock.results[1]!.value;
  expect(stop.mock.calls.map(([ref]) => ref)).toEqual([item.ref, replacement.ref]);
  await broker.close();
});

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>(done => { resolve = done; });
  return { promise, resolve };
}

it("retains registered failures, retries orphan cleanup and drains destruction on close", async () => {
  const registered = record(), orphan = record();
  const broker = await runtime(true, id => id === registered.ref.sessionId ? { id } as SessionRecord : undefined);
  const retire = vi.spyOn(broker.executions, "retire");
  vi.spyOn(OrbStackExecutor.prototype, "stop").mockImplementation(async ref => ({ ref, state: "stopped" }));
  const pending = deferred(), entered = deferred();
  const destroy = vi.spyOn(OrbStackExecutor.prototype, "destroy").mockRejectedValueOnce(new Error("offline"))
    .mockImplementation(async () => { entered.resolve(); await pending.promise; });
  for (const item of [registered, orphan]) {
    await store.put({ ...item, phase: "failed", failure: "prepare", cleanupEligibleAt: iso(0), manifestRef: "saved" });
  }
  await vi.advanceTimersByTimeAsync(60000);
  await expect(retire.mock.results[0]!.value).rejects.toThrow("offline");
  await vi.advanceTimersByTimeAsync(60000);
  await entered.promise;
  let closed = false;
  const closing = broker.close().then(() => { closed = true; });
  await vi.advanceTimersByTimeAsync(60000);
  expect(closed).toBe(false);
  pending.resolve();
  await closing;
  expect(destroy.mock.calls.map(([ref]) => ref.sessionId)).toEqual([orphan.ref.sessionId, orphan.ref.sessionId]);
  expect(store.get(registered.ref.sessionId)?.phase).toBe("failed");
  expect(store.get(orphan.ref.sessionId)?.phase).toBe("destroyed");
  expect(vi.getTimerCount()).toBe(0);
});

it("advances the timer for an earlier deadline and drains an in-flight stop", async () => {
  const broker = await runtime();
  const later = record(2000), earlier = record(250);
  const pending = deferred(), entered = deferred();
  const stop = vi.spyOn(OrbStackExecutor.prototype, "stop").mockImplementation(async ref => {
    entered.resolve();
    await pending.promise;
    return { ref, state: "stopped" };
  });
  await store.put(later);
  await store.put(earlier);
  await vi.advanceTimersByTimeAsync(249);
  expect(stop).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  await entered.promise;
  expect(stop).toHaveBeenCalledWith(earlier.ref, false);
  let closed = false;
  const closing = broker.close().then(() => { closed = true; });
  await vi.advanceTimersByTimeAsync(3000);
  expect(closed).toBe(false);
  pending.resolve();
  await closing;
  expect(store.get(earlier.ref.sessionId)?.phase).toBe("stopped");
  expect(store.get(later.ref.sessionId)?.phase).toBe("running");
  expect(vi.getTimerCount()).toBe(0);
});

it("rechecks wall time between due candidates and isolates mutations", async () => {
  const first = record(), second = record();
  await store.put(first);
  await store.put(second);
  const due = store.due("timeout")[Symbol.iterator]();
  const candidate = due.next().value as ExecutionRecord;
  candidate.ref.generation++;
  expect(store.get(first.ref.sessionId)).toEqual(first);
  vi.setSystemTime(now - 1000);
  expect(due.next().done).toBe(true);
  expect([...store.due("timeout", now)]).toEqual([first, second]);
});

it.each(["timeout", "cleanup"])("fences a generation replaced after the %s stopping sync", async kind => {
  const broker = await runtime();
  const item = record();
  await store.put({ ...item, phase: kind === "timeout" ? "running" : "failed" });
  const put = store.put.bind(store);
  vi.spyOn(store, "put").mockImplementation(async frame => {
    await put(frame);
    if (frame.phase === "stopping") await put({ ...item, ref: { ...item.ref, generation: 2 } });
  });
  const stop = vi.spyOn(OrbStackExecutor.prototype, "stop").mockRejectedValue(new Error("unexpected stop"));
  if (kind === "timeout") await broker.executions.expireAttempts();
  else await expect(broker.executions.retire(item.ref.sessionId)).rejects.toThrow("EXECUTION_BINDING_CONFLICT");
  expect(stop).not.toHaveBeenCalled();
  expect(store.get(item.ref.sessionId)).toMatchObject({ phase: "running", ref: { generation: 2 } });
  await broker.close();
});
