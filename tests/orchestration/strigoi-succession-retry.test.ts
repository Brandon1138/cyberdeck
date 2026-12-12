import { afterEach, expect, it, vi } from "vitest";
import { successionFixture } from "./strigoi-succession-fixture.js";

type Fixture = Awaited<ReturnType<typeof successionFixture>>;
let current: Fixture | undefined;
async function fixture() { return current = await successionFixture(); }
afterEach(async () => {
  vi.useRealTimers();
  await current?.close();
  current = undefined;
});

it("bounds retirement persists over ten minutes of ENOSPC, then finishes on the next timer", async () => {
  const f = await fixture(), { lifecycle, succession } = f.runtime;
  const t = await succession!.renew(1, "storage fault", "storage");
  const put = f.sessions.put.bind(f.sessions), old = t.predecessor!.sessionId;
  let full = true;
  const attempts: number[] = [];
  vi.spyOn(f.sessions, "put").mockImplementation(async record => {
    if (record.id === old && record.exitCode !== null) {
      attempts.push(f.now());
      if (full) throw Object.assign(new Error("disk full"), { code: "ENOSPC" });
    }
    return put(record);
  });
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  vi.mocked(lifecycle.wakeSuccession).mockRestore();
  const wake = vi.spyOn(lifecycle, "wakeSuccession");
  const reconcile = vi.spyOn(lifecycle, "reconcile");
  const tick = async (ms: number) => {
    f.tick(ms);
    await vi.advanceTimersByTimeAsync(ms);
    await reconcile.mock.results.at(-1)!.value;
  };
  await lifecycle.reconcile(); // checkpoint submitted
  await tick(1000);
  expect((await lifecycle.inspect()).state.hold).toMatchObject({ code: "succession-io-error", detail: expect.stringContaining("ENOSPC") });
  const revision = (await f.bindings.strigoi.read()).revision;
  const start = f.now(), initial = attempts.length;
  // Session updates and control wakes cannot make a stuck disk spin between deadlines.
  for (let n = 0; n < 8; n++) await lifecycle.reconcile();
  expect(attempts).toHaveLength(initial);
  const firstDue = wake.mock.calls.at(-1)![0];
  lifecycle.wakeSuccession(f.now());
  await tick(0);
  for (let n = 0; n < 12 && f.now() < start + 600_000; n++) {
    const due = n === 0 ? firstDue : wake.mock.calls.at(-1)![0];
    const delay = due - f.now(), bound = Math.min(300_000, 1000 * 2 ** n);
    expect(delay).toBeGreaterThanOrEqual(bound * 0.8);
    expect(delay).toBeLessThanOrEqual(bound);
    await tick(Math.min(delay, start + 600_000 - f.now()));
  }
  expect(f.now() - start).toBe(600_000);
  expect(attempts.length - initial).toBe(9);
  expect(attempts.length).toBeLessThanOrEqual(11);
  expect(f.onError).toHaveBeenCalledExactlyOnceWith(expect.stringContaining("ENOSPC"));
  expect((await f.bindings.strigoi.read()).revision).toBe(revision);
  expect(f.spawn).toHaveBeenCalledOnce();
  full = false;
  await tick(wake.mock.calls.at(-1)![0] - f.now());
  expect(wake.mock.calls.at(-1)![0] - f.now()).toBeLessThanOrEqual(1000);
  await tick(1000);
  const recovered = await lifecycle.inspect();
  expect(recovered.state.hold).toBeUndefined();
  expect(recovered.state.transition?.phase).toBe("complete");
  expect(f.spawn).toHaveBeenCalledTimes(2);
  expect(f.submitted.map(turn => turn.kind)).toEqual(["checkpoint", "adoption"]);
  expect(f.activeHighWater).toBe(1);
});

it.each(["cancelled", "exited"] as const)("parks an exhausted %s successor across updates and restart until explicit resume", async label => {
  const f = await fixture();
  f.delivery.needsAdoption.mockResolvedValue(false);
  f.emitExit();
  await f.runtime.lifecycle.reconcile();
  const before = await f.bindings.strigoi.read(), id = before.activeBinding!.sessionId;
  expect(before.transition).toMatchObject({ phase: "adopting", adoptionDeferred: true });
  await f.bindings.strigoi.compareAndSwap(before.revision, "last-replacement", {
    ...before, revision: before.revision + 1, transition: { ...before.transition!, recoveryAttempts: 3 },
  });
  if (label === "cancelled") await f.registry.stopResidentProcess(id);
  else f.emitExit(2);
  await f.runtime.lifecycle.reconcile();
  const held = await f.bindings.strigoi.read();
  expect(f.registry.get(id)).toMatchObject({ executionState: label, exitCode: 0 });
  expect(held.hold?.code).toBe("recovery-retries-exhausted");
  const writes = vi.spyOn(f.sessions, "put");
  await f.reconstruct(true);
  const retirement = vi.spyOn(f.registry, "residentRetirement");
  for (let i = 0; i < 10; i++) {
    f.tick(60_000);
    await f.runtime.lifecycle.reconcile();
    await f.drive(held.transition!.id, 1);
  }
  expect(retirement).not.toHaveBeenCalled();
  expect(f.runtime.lifecycle.wakeSuccession).not.toHaveBeenCalled();
  expect(writes).not.toHaveBeenCalled();
  expect((await f.bindings.strigoi.read()).revision).toBe(held.revision);
  expect(await f.registry.residentRetirement(id, 1)).toBe("confirmed");
  expect(await f.registry.residentRetirement(id, 1)).toBe("confirmed");
  expect(writes).toHaveBeenCalledOnce();
  await f.runtime.lifecycle.setDesired("enabled", "explicit-resume");
  await f.runtime.lifecycle.reconcile();
  f.tick(1001);
  await f.runtime.lifecycle.reconcile();
  expect((await f.bindings.strigoi.read()).incarnation).toBe(3);
  expect(f.spawn).toHaveBeenCalledTimes(3);
  expect(f.submitted).toHaveLength(0);
});

it("backs off repeated false steps without continually rewriting the same participant hold", async () => {
  const f = await fixture(), { lifecycle, succession } = f.runtime;
  // The resident schema normalizes key order when replaying a hold.
  f.workers.reconcile.mockResolvedValue([{ sourceIds: [], code: "blocked", detail: "Not ready" }]);
  const t = await succession!.renew(1, "participant", "participant");
  const state = await f.drive(t.id, 3);
  expect(state.hold?.code).toBe("blocked");
  for (let n = 0; n < 4; n++) {
    const delay = vi.mocked(lifecycle.wakeSuccession).mock.calls.at(-1)![0] - f.now();
    expect(delay).toBeGreaterThanOrEqual(800 * 2 ** n);
    expect(delay).toBeLessThanOrEqual(1000 * 2 ** n);
    f.tick(delay);
    await lifecycle.reconcile();
  }
  expect((await f.bindings.strigoi.read()).revision).toBe(state.revision);
  f.workers.reconcile.mockResolvedValue([]);
  f.tick(16_000);
  await lifecycle.reconcile();
  expect((await f.bindings.strigoi.read()).transition?.phase).toBe("complete");
});

it("clears a transient journal read hold when the active lifecycle recovers without a phase change", async () => {
  const f = await fixture(), { lifecycle } = f.runtime;
  const read = vi.spyOn(f.bindings.strigoi, "read").mockRejectedValueOnce(Object.assign(new Error("journal"), { code: "EIO" }));
  await lifecycle.reconcile();
  await lifecycle.reconcile();
  expect(read).toHaveBeenCalledOnce();
  expect((await lifecycle.inspect()).state.hold?.code).toBe("succession-io-error");
  f.tick(1001);
  await lifecycle.reconcile();
  expect((await lifecycle.inspect()).state.hold).toBeUndefined();
  expect(f.spawn).toHaveBeenCalledOnce();
});

it.each(["EIO", "EROFS"])("retries wrapped %s during seal without rewriting a completed checkpoint", async code => {
  const f = await fixture(), { lifecycle, succession } = f.runtime;
  const t = await succession!.renew(1, "packet storage", "seal");
  await f.drive(t.id, 1);
  const fault = new Error("storage", { cause: Object.assign(new Error("write failed"), { code }) });
  const packets = vi.spyOn(f.evidence.packets, "write").mockRejectedValueOnce(fault).mockRejectedValueOnce(fault);
  f.tick(1001);
  await lifecycle.reconcile();
  const held = await lifecycle.inspect();
  expect(held.state.hold?.detail).toContain(code);
  expect(held.readiness).toBe("held");
  expect(f.trace).not.toContain("stop");
  f.tick(1001);
  await lifecycle.reconcile();
  expect((await f.bindings.strigoi.read()).revision).toBe(held.state.revision);
  expect(f.onError).toHaveBeenCalledOnce();
  f.tick(1001);
  await lifecycle.reconcile();
  expect(packets).toHaveBeenCalledTimes(2);
  f.tick(1000);
  await lifecycle.reconcile();
  f.tick(1001);
  await lifecycle.reconcile();
  expect((await lifecycle.inspect()).state.transition?.phase).toBe("complete");
  expect(f.submitted.map(turn => turn.kind)).toEqual(["checkpoint", "adoption"]);
});

it("backs off thrown errors, resets on epoch change and never rearms on suspension", async () => {
  const f = await fixture(), { lifecycle, succession } = f.runtime;
  await succession!.renew(1, "boundary", "boundary");
  const error = new Error("boundary unavailable");
  const boundary = vi.spyOn(f.turns, "boundary").mockRejectedValue(error);
  const wake = vi.mocked(lifecycle.wakeSuccession);
  for (const bound of [1000, 2000, 4000]) {
    await expect(lifecycle.reconcile()).rejects.toBe(error);
    const delay = wake.mock.calls.at(-1)![0] - f.now();
    expect(delay).toBeGreaterThanOrEqual(bound * 0.8);
    expect(delay).toBeLessThanOrEqual(bound);
    await lifecycle.reconcile();
    f.tick(delay);
  }
  expect(boundary).toHaveBeenCalledTimes(3);
  await lifecycle.setDesired("enabled", "retry-epoch");
  await expect(lifecycle.reconcile()).rejects.toBe(error);
  expect(wake.mock.calls.at(-1)![0] - f.now()).toBeLessThanOrEqual(1000);
  await lifecycle.setDesired("suspended", "stop");
  wake.mockClear();
  f.tick(600_000);
  await lifecycle.reconcile();
  expect(wake).not.toHaveBeenCalled();
  expect(boundary).toHaveBeenCalledTimes(4);
});
