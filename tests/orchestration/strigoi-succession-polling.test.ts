import { randomUUID } from "node:crypto";
import { setImmediate } from "node:timers/promises";
import { afterEach, expect, it, vi } from "vitest";
import { InstructionQueue } from "../../src/orchestration/instruction-queue.js";
import { StrigoiControl } from "../../src/orchestration/strigoi-control.js";
import { StrigoiDelivery } from "../../src/orchestration/strigoi-delivery.js";
import { StrigoiTurns } from "../../src/orchestration/strigoi-turns.js";
import { successionFixture } from "./strigoi-succession-fixture.js";

type Fixture = Awaited<ReturnType<typeof successionFixture>>;
let current: Fixture | undefined;
async function fixture() { return current = await successionFixture(); }
afterEach(async () => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  await current?.close();
  current = undefined;
});

function timers(f: Fixture) {
  const { lifecycle } = f.runtime;
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  vi.mocked(lifecycle.wakeSuccession).mockRestore();
  const wake = vi.spyOn(lifecycle, "wakeSuccession"), reconcile = vi.spyOn(lifecycle, "reconcile");
  const tick = async (ms: number) => {
    f.tick(ms);
    await vi.advanceTimersByTimeAsync(ms);
  };
  const poll = async (ms: number) => {
    const calls = reconcile.mock.calls.length;
    await tick(ms);
    expect(reconcile.mock.calls.length).toBeGreaterThan(calls);
    await reconcile.mock.results.at(-1)!.value;
  };
  return { tick, poll, reconcile, wake };
}

it("retries the first journal read EIO after renewal from the timer alone", async () => {
  const f = await fixture(), { lifecycle, succession } = f.runtime;
  await succession!.renew(1, "read outage", "renew");
  const { poll } = timers(f);
  const read = vi.spyOn(f.bindings.strigoi["journal"], "readSnapshot")
    .mockRejectedValueOnce(Object.assign(new Error("journal read"), { code: "EIO" }));
  lifecycle.wakeSuccession(f.now());
  await poll(0);
  expect(read).toHaveBeenCalledOnce();
  expect(f.onError).toHaveBeenCalledExactlyOnceWith(expect.stringContaining("EIO"));
  const held = await lifecycle.inspect();
  expect(held.state.hold?.code).toBe("succession-io-error");
  expect(held.state.transition?.phase).toBe("requested");
  await poll(1000);
  expect(f.submitted.map(t => t.kind)).toEqual(["checkpoint"]);
  expect((await lifecycle.inspect()).state.hold).toBeUndefined();
  await poll(1000);
  await poll(1000);
  expect((await lifecycle.inspect()).state.transition?.phase).toBe("complete");
  expect(f.onError).toHaveBeenCalledOnce();
});

it("does not turn a journal validation failure into a transient storage retry", async () => {
  const f = await fixture(), { lifecycle } = f.runtime;
  const cause = new SyntaxError("invalid record");
  vi.spyOn(f.bindings.strigoi["journal"], "readSnapshot").mockRejectedValueOnce(cause);
  await expect(lifecycle.reconcile()).rejects.toMatchObject({ code: "STRIGOI_CORRUPT_STATE", cause });
  expect(lifecycle.wakeSuccession).not.toHaveBeenCalled();
  expect(f.submitted).toHaveLength(0);
});

it.each([101_600, 120_000])("keeps the first checkpoint deadline when readiness changes at %i ms", async changeAt => {
  const f = await fixture(), { lifecycle, succession } = f.runtime;
  vi.spyOn(Math, "random").mockReturnValue(0);
  const t = await succession!.renew(1, "changing readiness", "renew");
  const truth = f.registry.workerTruth(t.predecessor!.sessionId);
  vi.spyOn(f.registry, "workerTruth").mockReturnValue({ ...truth, state: "idle", modalOpen: false });
  const ready = vi.spyOn(f.registry, "readyForInstruction").mockResolvedValue(false);
  const turns = new StrigoiTurns(f.registry, f.transcripts, async () => "checkpoint");
  vi.spyOn(f.turns, "boundary").mockImplementation(turns.boundary.bind(turns));
  const { tick, poll, wake } = timers(f);
  const start = Date.parse(t.requestedAt!);
  const checkAt = async (elapsed: number) => {
    ready.mockClear();
    if (elapsed === changeAt) ready.mockResolvedValueOnce(true);
    await poll(start + elapsed - f.now());
    expect(ready).toHaveBeenCalledTimes(elapsed === changeAt ? 2 : 1);
  };
  await lifecycle.reconcile();
  for (let delay = 800; delay < 51_200; delay *= 2) await poll(delay);
  await checkAt(101_600);
  expect(wake.mock.calls.at(-1)![0]).toBe(start + 120_000);
  await tick(start + 119_999 - f.now());
  expect((await lifecycle.inspect()).state.hold).toBeUndefined();
  await checkAt(120_000);
  expect(f.submitted).toHaveLength(0);
  expect((await lifecycle.inspect()).state.hold?.code).toBe("awaiting-safe-boundary");
  expect(wake.mock.calls.at(-1)![0]).toBeGreaterThan(f.now());
});

it.each([
  ["busy", 120_000, "awaiting-safe-boundary"],
  ["refused", 120_000, "awaiting-safe-boundary"],
  ["unknown", 120_000, "checkpoint-outcome-unresolved"],
  ["native", 600_000, "checkpoint-outcome-unresolved"],
  ["adoption", 120_000, "adoption-outcome-unresolved"],
] as const)("caps accumulated backoff at the %s hold deadline", async (mode, timeout, code) => {
  const f = await fixture(), { lifecycle, succession } = f.runtime;
  vi.spyOn(Math, "random").mockReturnValue(0);
  const t = await succession!.renew(1, "deadline", "renew");
  if (mode === "busy") f.setBoundary("busy");
  if (mode === "adoption") { await f.drive(t.id, 1); f.tick(5000); }
  f.setAutoComplete(false);
  const deadline = f.now() + timeout;
  await lifecycle.reconcile();
  if (mode === "native") f.results.set(f.submitted[0]!.id, { outcome: "unknown", nativeTurnObserved: true });
  if (mode === "refused") {
    f.results.set(f.submitted[0]!.id, { outcome: "terminated" });
    f.setBoundary("busy");
  }
  const due = () => vi.mocked(lifecycle.wakeSuccession).mock.calls.at(-1)![0];
  for (let i = 0; i < 20 && due() < deadline; i++) {
    expect(due()).toBeGreaterThan(f.now());
    f.tick(due() - f.now());
    await lifecycle.reconcile();
  }
  f.tick(deadline - 1 - f.now());
  await lifecycle.reconcile();
  expect((await lifecycle.inspect()).state.hold).toBeUndefined();
  const scheduled = due();
  f.tick(1);
  await lifecycle.reconcile();
  expect({ lateBy: scheduled - deadline, hold: (await lifecycle.inspect()).state.hold?.code }).toEqual({ lateBy: 0, hold: code });
  expect(due()).toBeGreaterThan(deadline);
  expect(f.submitted).toHaveLength(mode === "busy" ? 0 : mode === "adoption" ? 2 : 1);
});

function wireDelivery(f: Fixture, demand = async () => false) {
  const { admission, lifecycle, continuity, succession } = f.runtime;
  const instructions = new InstructionQueue(f.registry, f.bindings, f.evidence.instructionStore, undefined, admission);
  const delivery = new StrigoiDelivery({
    repository: f.bindings.strigoi, registry: f.registry, bindings: f.bindings, admission, instructions,
    workflows: { continuationHolds: async () => [] }, authorizeWorker: async () => { throw new Error("unexpected worker"); }, demand,
  });
  const flush = vi.spyOn(delivery, "flush");
  Object.assign(f.delivery, { flush: () => delivery.flush(), needsAdoption: delivery.needsAdoption.bind(delivery) });
  const control = new StrigoiControl({ repository: f.bindings.strigoi, registry: f.registry, admission,
    lifecycle, continuity: continuity!, succession: succession!, delivery, validateSelection: async () => {} });
  return { control, flush, delivery, instructions };
}

it.each(["before", "after"])("keeps an explicit submit wake fired %s a capped deferred-adoption poll returns", async timing => {
  const f = await fixture(), { lifecycle } = f.runtime;
  vi.spyOn(Math, "random").mockReturnValue(0);
  const demand = vi.fn(async () => false);
  const { control } = wireDelivery(f, demand);
  f.emitExit();
  await lifecycle.reconcile();
  const delay = () => vi.mocked(lifecycle.wakeSuccession).mock.calls.at(-1)![0] - f.now();
  for (let i = 0; i < 10; i++) {
    f.tick(delay());
    await lifecycle.reconcile();
  }
  expect(delay()).toBe(240_000);
  f.tick(delay());
  const { tick, poll, reconcile } = timers(f);
  let release!: (value: boolean) => void, entered!: () => void;
  const started = new Promise<void>(resolve => { entered = resolve; });
  demand.mockImplementationOnce(() => new Promise(resolve => { release = resolve; entered(); }));
  const pending = lifecycle.reconcile();
  await started;
  try {
    const accepted = await control.submit("new work during poll", randomUUID());
    expect(accepted.status).toBe("accepted");
    if (timing === "before") {
      await tick(0);
      expect(reconcile).toHaveBeenCalledTimes(2);
    }
  } finally { release(false); }
  await pending;
  if (timing === "after") await poll(0);
  expect(f.submitted.map(t => t.kind)).toEqual(["adoption"]);
  expect(f.activeHighWater).toBe(1);
});

it("preserves storage backoff when a wake races a failing demand read", async () => {
  const f = await fixture(), { lifecycle } = f.runtime;
  f.delivery.needsAdoption.mockResolvedValue(false);
  f.emitExit();
  await lifecycle.reconcile();
  f.tick(1000);
  const { tick, poll, wake } = timers(f);
  f.delivery.needsAdoption.mockImplementationOnce(async () => {
    lifecycle.wakeSuccession(f.now());
    await tick(0);
    throw Object.assign(new Error("read demand"), { code: "EIO" });
  });
  await lifecycle.reconcile();
  const delay = wake.mock.calls.at(-1)![0] - f.now();
  expect(delay).toBeGreaterThanOrEqual(1600);
  await tick(delay - 1);
  expect(f.delivery.needsAdoption).toHaveBeenCalledTimes(2);
  expect(f.onError).toHaveBeenCalledOnce();
  await poll(1);
  expect(f.delivery.needsAdoption).toHaveBeenCalledTimes(3);
  expect((await lifecycle.inspect()).state.hold).toBeUndefined();
});

it("preserves a durable launch deadline across an in-flight wake", async () => {
  const f = await fixture(), { lifecycle, succession, manager } = f.runtime;
  const t = await succession!.renew(1, "launch race", "renew");
  await f.drive(t.id, 1);
  f.tick(1000);
  const { tick, poll, wake } = timers(f);
  const prepare = vi.spyOn(manager, "prepareResident").mockImplementationOnce(async () => {
    lifecycle.wakeSuccession(f.now());
    await tick(0);
    throw Object.assign(new Error("launch unavailable"), { code: "EAGAIN" });
  });
  await lifecycle.reconcile();
  const launchAt = Date.parse((await f.bindings.strigoi.read()).transition!.nextAttemptAt!);
  expect(launchAt - f.now()).toBe(1000);
  expect(wake.mock.calls.at(-1)![0]).toBe(launchAt);
  await tick(999);
  expect(prepare).toHaveBeenCalledOnce();
  await poll(1);
  expect(prepare).toHaveBeenCalledTimes(2);
  expect(f.spawn).toHaveBeenCalledTimes(2);
});

async function passiveFixture() {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  const f = await fixture();
  // Remove the unrelated native poll before enabling lifecycle timers and registry delivery.
  vi.clearAllTimers();
  return f;
}

it("replays one suppressed flush on the first resident after timer recovery without another update", async () => {
  const f = await passiveFixture(), { lifecycle } = f.runtime;
  expect(f.original.transition?.predecessor).toBeUndefined();
  vi.spyOn(Math, "random").mockReturnValue(0);
  vi.spyOn(Date, "now").mockImplementation(f.now);
  const { control, delivery, instructions, flush } = wireDelivery(f);
  const submit = vi.spyOn(f.registry, "submitInstruction").mockImplementation(async (...args) =>
    args[5]!(async () => ({ state: "rendered" as const, at: new Date().toISOString() })));
  const subscribe = vi.spyOn(f.registry, "onSessionUpdate");
  const { reconcile, tick, poll } = timers(f);
  instructions.start();
  try {
    f.runtime.start();
    await setImmediate();
    await reconcile.mock.results[0]!.value;
    await setImmediate();
    await flush.mock.results[0]!.value;
    const prepare = delivery.prepare.bind(delivery);
    vi.spyOn(delivery, "prepare").mockImplementationOnce((...args) => {
      vi.spyOn(f.bindings.strigoi["journal"], "readSnapshot")
        .mockRejectedValueOnce(Object.assign(new Error("delivery read"), { code: "EIO" }));
      return prepare(...args);
    });
    const queued = await control.submit("passive resident input", randomUUID());
    expect(queued.status).toBe("queued");
    expect(submit).not.toHaveBeenCalled();
    flush.mockClear();
    vi.spyOn(f.bindings["journal"], "readSelected")
      .mockRejectedValueOnce(Object.assign(new Error("binding read"), { code: "EIO" }));
    const resident = f.original.activeBinding!.sessionId;
    const truth = f.registry.workerTruth(resident);
    vi.spyOn(f.registry, "workerTruth").mockReturnValueOnce({ ...truth, composerOccupied: !truth.composerOccupied });
    subscribe.mock.calls[0]![0](resident);
    await setImmediate();
    await reconcile.mock.results.at(-1)!.value;
    expect((await lifecycle.inspect()).state.hold?.code).toBe("succession-io-error");
    await tick(799);
    expect(flush).not.toHaveBeenCalled();
    await poll(1);
    await setImmediate();
    expect(flush).toHaveBeenCalledOnce();
    await flush.mock.results[0]!.value;
    expect((await lifecycle.inspect()).state.hold).toBeUndefined();
    await tick(600_000);
    expect(reconcile).toHaveBeenCalledTimes(3); // startup, update, retry
    const record = (await instructions.list()).find(r => r.id === queued.id);
    expect({ flushes: flush.mock.calls.length, attempts: submit.mock.calls.length, status: record?.status })
      .toEqual({ flushes: 1, attempts: 1, status: "rendered" });
    expect(f.onError).toHaveBeenCalledExactlyOnceWith(expect.stringContaining("EIO"));
  } finally { instructions.stop(); await instructions.drain(); }
});

it("discards the suppressed passive flush when disposed during storage recovery", async () => {
  const f = await passiveFixture(), { lifecycle } = f.runtime;
  const { flush } = wireDelivery(f);
  const { reconcile, poll } = timers(f);
  vi.spyOn(f.bindings["journal"], "readSelected")
    .mockRejectedValueOnce(Object.assign(new Error("binding read"), { code: "EIO" }));
  f.runtime.start();
  await setImmediate();
  await reconcile.mock.results[0]!.value;
  expect((await lifecycle.inspect()).state.hold?.code).toBe("succession-io-error");
  const active = lifecycle.reconcileActive.bind(lifecycle);
  vi.spyOn(lifecycle, "reconcileActive").mockImplementationOnce(async epoch => {
    await active(epoch);
    f.runtime.dispose();
  });
  await poll(1000);
  await setImmediate();
  expect(lifecycle.reconcileActive).toHaveBeenCalledOnce();
  expect(flush).not.toHaveBeenCalled();
});

it("blocks subscription flushes during a storage hold and recovers on the timer", async () => {
  const f = await fixture(), { lifecycle, succession } = f.runtime;
  // Launch the successor under fake time so its 1.5 s native poll cannot add a sixth update.
  const { reconcile, poll } = timers(f);
  const t = await succession!.renew(1, "delivery", "renew");
  expect((await f.drive(t.id)).transition?.phase).toBe("complete");
  const { flush } = wireDelivery(f);
  const list = vi.spyOn(f.evidence.instructionStore, "listUnsettled").mockRejectedValue(Object.assign(new Error("instructions"), { code: "EIO" }));
  const subscribe = vi.spyOn(f.registry, "onSessionUpdate");
  f.runtime.start();
  const update = subscribe.mock.calls[0]![0];
  const resident = (await f.bindings.strigoi.read()).activeBinding!.sessionId;
  const truth = f.registry.workerTruth(resident);
  const observe = vi.spyOn(f.registry, "workerTruth");
  for (let i = 0; i <= 5; i++) {
    if (i) {
      observe.mockReturnValueOnce({ ...truth, completedTurns: truth.completedTurns + i });
      update(resident);
    }
    await setImmediate();
    expect(reconcile).toHaveBeenCalledTimes(i + 1);
    await reconcile.mock.results.at(-1)!.value;
    await setImmediate();
    await flush.mock.results.at(-1)!.value.catch(() => {});
  }
  expect({ flushes: flush.mock.calls.length, errors: f.onError.mock.calls.length }).toEqual({ flushes: 1, errors: 1 });
  expect(f.onError).toHaveBeenCalledWith(expect.stringContaining("EIO"));
  expect(list).toHaveBeenCalledOnce();
  expect((await lifecycle.inspect()).state.hold?.code).toBe("succession-io-error");
  list.mockRestore();
  await poll(1000);
  expect(flush).toHaveBeenCalledTimes(2);
  expect((await lifecycle.inspect()).state.hold).toBeUndefined();
  expect(f.onError).toHaveBeenCalledOnce();
});
