import { setImmediate } from "node:timers/promises";
import { expect, it, vi } from "vitest";
import { composeStrigoiRuntime } from "../../src/broker/strigoi-runtime.js";
import { InstructionQueue } from "../../src/orchestration/instruction-queue.js";
import { StrigoiDelivery, type StrigoiDeliveryOptions } from "../../src/orchestration/strigoi-delivery.js";
import type { InstructionRecord } from "../../src/domain/instruction.js";

it.each([0, 5])("ignores unrelated output with %i unsettled resident instructions", async count => {
  let update!: (id: string) => void;
  let modalOpen = false;
  const registry = {
    get: (id: string) => ({ id, kind: id === "worker" ? "worker" : "orchestrator", generation: 1, executionState: "active", exitCode: null }),
    workerTruth: () => ({ modalOpen }), ownsProcess: () => true,
    setResidentLifecycle: () => {}, onSessionUpdate: (listener: typeof update) => { update = listener; return () => {}; },
  };
  const state = { revision: 1, activeBinding: { sessionId: "resident" }, desired: "enabled", activeGeneration: 1, incarnation: 1 };
  const repository = { read: async () => state, retentionPins: async () => new Set(["resident"]),
    compareAndSwap: async (_revision: number, _mutation: string, next: typeof state) => Object.assign(state, next) };
  const admission = { freeze: async () => {}, reopen: async () => {} };
  const bindings = { findBySessionId: async () => ({ kind: "resident" }), withAuthority: async (run: () => unknown) => run() };
  const rows = Array.from({ length: 1000 }, (_, i) => ({
    id: String(i), actorSessionId: "resident", targetSessionId: "target", status: i < count ? "submitted" : "completed",
  } as InstructionRecord));
  const list = vi.fn(async (id?: string) => rows.filter(row => !id || row.targetSessionId === id));
  const listUnsettled = vi.fn(async () => rows.slice(0, count));
  const store = { list, listUnsettled, get: async (id: string) => rows[Number(id)], put: async () => {} };
  const instructions = new InstructionQueue(registry as never, bindings as never, store);
  const shared = { registry, repository, admission, bindings };
  const delivery = new StrigoiDelivery({ ...shared, instructions } as unknown as StrigoiDeliveryOptions);
  const flush = vi.spyOn(delivery, "flush"), report = vi.fn();
  const runtime = await composeStrigoiRuntime({ ...shared, continuity: {}, succession: { delivery }, onError: report } as unknown as Parameters<typeof composeStrigoiRuntime>[0]);
  try {
    runtime.start();
    await setImmediate();
    expect(flush).toHaveBeenCalledOnce();
    flush.mockClear(); list.mockClear(); listUnsettled.mockClear();
    update("worker");
    await setImmediate();
    expect({ flushes: flush.mock.calls.length, globalLists: list.mock.calls.filter(([id]) => !id).length })
      .toEqual({ flushes: 0, globalLists: 0 });
    update("peer"); update("resident");
    await setImmediate();
    expect(flush).not.toHaveBeenCalled();
    expect(listUnsettled).not.toHaveBeenCalled();
    modalOpen = true; update("resident"); await setImmediate();
    expect(state).toMatchObject({ hold: { code: "provider-permission-modal" } });
    modalOpen = false; update("resident"); await setImmediate();
    expect(state).toHaveProperty("hold", undefined);
    expect(flush).toHaveBeenCalledTimes(2);
    expect(list).not.toHaveBeenCalled();
    flush.mockClear();
    update("target"); await setImmediate();
    expect(flush).toHaveBeenCalledTimes(count ? 1 : 0);
    expect(report).not.toHaveBeenCalled();
  } finally { runtime.dispose(); }
});
