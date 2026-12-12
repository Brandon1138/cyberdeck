import * as fs from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, it, vi } from "vitest";
import type { SessionRecord } from "../../../src/domain/session.js";
import { SessionCatalog } from "../../../src/orchestration/session/session-catalog.js";
import { SessionLifecycleController } from "../../../src/orchestration/session/session-lifecycle-controller.js";
import type { RuntimeSession, SessionRegistryOptions } from "../../../src/orchestration/session/session-registry-ports.js";
import { SessionStore } from "../../../src/persistence/session-store.js";

vi.mock("node:fs/promises", async original => ({ ...await original<typeof import("node:fs/promises")>() }));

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

it("requires a real exit and confirms an exact recovered receipt only once", async () => {
  const f = fixture(0);
  f.runtime.terminalFinalizing = true;
  expect(await f.check()).toBe("unknown");
  delete f.runtime.terminalFinalizing;
  expect(await f.check()).toBe("confirmed");
  expect(await f.check()).toBe("confirmed");
  expect(f.put).toHaveBeenCalledOnce();
  const stopped = fixture(null);
  expect(await stopped.check()).toBe("unknown");
  expect(stopped.put).not.toHaveBeenCalled();
  const lost = fixture(-1);
  lost.probe.mockReturnValue(false);
  expect(await lost.check()).toBe("unknown");
  expect(lost.put).not.toHaveBeenCalled();
});

it("rejects a visible exit after restart until a catalog sync succeeds", async () => {
  const root = await fs.mkdtemp(join(tmpdir(), "retirement-restart-"));
  const writer = new SessionStore(root), open = fs.open, now = new Date().toISOString();
  const exit: SessionRecord = {
    id: "11111111-1111-4111-8111-111111111111", generation: 1, provider: "codex", model: "gpt-5.6-sol",
    cwd: root, detached: true, sandbox: "read-only", executor: "host", kind: "orchestrator", name: "Strigoi",
    createdAt: now, updatedAt: now, meaningfulUpdatedAt: now, executionState: "exited", attachmentState: "detached",
    pid: 4321, exitCode: 0, childIds: [], attentionState: "done", latestPreview: "",
  };
  let failing = true, attempts = 0;
  const fault = Object.assign(new Error("catalog sync"), { code: "EIO" });
  const opened = vi.spyOn(fs, "open").mockImplementation(async (path, flags, mode) => {
    const handle = await open(path, flags, mode);
    if (path === writer.path) {
      const sync = handle.sync.bind(handle);
      vi.spyOn(handle, "sync").mockImplementation(async () => {
        attempts++;
        if (failing) throw fault;
        await sync();
      });
    }
    return handle;
  });
  const restart = async () => {
    const store = new SessionStore(root), recoveredSessions = await store.load();
    expect(recoveredSessions).toEqual([exit]);
    const catalog = new SessionCatalog({ store, recoveredSessions } as unknown as SessionRegistryOptions);
    catalog.sessions.set(exit.id, { record: structuredClone(recoveredSessions[0]!) } as RuntimeSession);
    const controller = new SessionLifecycleController({ catalog, assembly: {} as never, observer: {} as never, bus: {} as never });
    return { put: vi.spyOn(store, "put"), check: () => controller.residentRetirement(exit.id, 1) };
  };
  try {
    await expect(writer.put(exit)).rejects.toBe(fault);
    const interrupted = await restart();
    await expect(interrupted.check()).rejects.toBe(fault);
    expect(attempts).toBe(2);
    // The base SessionStore's failed writer cannot retry. Recover with another fresh store.
    failing = false;
    const recovered = await restart();
    expect(await recovered.check()).toBe("confirmed");
    expect(attempts).toBe(3);
    for (let pass = 0; pass < 20; pass++) expect(await recovered.check()).toBe("confirmed");
    expect(recovered.put).toHaveBeenCalledOnce();
  } finally {
    opened.mockRestore();
    await fs.rm(root, { recursive: true, force: true });
  }
});
