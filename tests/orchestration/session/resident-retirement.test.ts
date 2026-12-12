import { expect, it, vi } from "vitest";
import type { SessionRecord } from "../../../src/domain/session.js";
import { SessionCatalog } from "../../../src/orchestration/session/session-catalog.js";
import { SessionLifecycleController } from "../../../src/orchestration/session/session-lifecycle-controller.js";
import type { RuntimeSession, SessionRegistryOptions } from "../../../src/orchestration/session/session-registry-ports.js";

function pendingWrite() {
  let resolve!: () => void, reject!: (error: Error) => void;
  const promise = new Promise<void>((complete, fail) => { resolve = complete; reject = fail; });
  return { promise, resolve, reject };
}

function fixture(exitCode: number | null) {
  const record = { id: "resident", generation: 1, pid: 123, recoveryProcessGroup: 123, executor: "host",
    executionState: "cancelled", childIds: [], exitCode } as unknown as SessionRecord;
  const runtime = { record } as RuntimeSession;
  const put = vi.fn(async (_record: SessionRecord) => {});
  const catalog = new SessionCatalog({ store: { put }, recoveredSessions: [structuredClone(record)] } as unknown as SessionRegistryOptions);
  catalog.sessions.set(record.id, runtime);
  const probe = vi.fn(() => true);
  const controller = new SessionLifecycleController({ catalog, hostProcessGroupAbsent: probe,
    assembly: {} as never, observer: {} as never, bus: {} as never });
  return { runtime, record, put, probe, check: () => controller.residentRetirement(record.id, 1) };
}

it("shares an in-flight host absence write and retries an unsynced receipt before confirming", async () => {
  const f = fixture(-1);
  const pending = pendingWrite();
  f.put.mockReturnValueOnce(pending.promise);
  const first = f.check(), second = f.check();
  expect(f.put).toHaveBeenCalledOnce();
  const receipt = structuredClone(f.record.retirementObservation);
  expect(receipt).toMatchObject({ generation: 1, pid: 123, processGroup: 123, kind: "host-process-group-absent" });
  const failure = Object.assign(new Error("fsync failed"), { code: "EIO" });
  pending.reject(failure);
  await expect(Promise.allSettled([first, second])).resolves.toEqual([
    { status: "rejected", reason: failure }, { status: "rejected", reason: failure },
  ]);
  expect(await f.check()).toBe("confirmed");
  expect(await f.check()).toBe("confirmed");
  expect(f.put).toHaveBeenCalledTimes(2);
  expect(f.probe).toHaveBeenCalledOnce();
  expect(f.record.exitCode).toBe(-1);
  expect(f.put.mock.calls[1]![0].retirementObservation).toEqual(receipt);
  f.record.pid = 124;
  expect(await f.check()).toBe("unknown");
});

it("never authorizes a changed generation after awaiting fsync", async () => {
  const f = fixture(-1);
  const pending = pendingWrite();
  f.put.mockReturnValueOnce(pending.promise);
  const waiting = f.check();
  f.record.generation = 2;
  pending.resolve();
  expect(await waiting).toBe("unknown");
  expect(await f.check()).toBe("unknown");
});

it("requires a real exit and accepts an exact recovered receipt without writing", async () => {
  const f = fixture(0);
  f.runtime.terminalFinalizing = true;
  expect(await f.check()).toBe("unknown");
  delete f.runtime.terminalFinalizing;
  expect(await f.check()).toBe("confirmed");
  expect(await f.check()).toBe("confirmed");
  expect(f.put).not.toHaveBeenCalled();
  const stopped = fixture(null);
  expect(await stopped.check()).toBe("unknown");
  expect(stopped.put).not.toHaveBeenCalled();
  const lost = fixture(-1);
  lost.probe.mockReturnValue(false);
  expect(await lost.check()).toBe("unknown");
  expect(lost.put).not.toHaveBeenCalled();
});
