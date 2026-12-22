import { afterEach, expect, it, vi } from "vitest";
import { successionFixture } from "./strigoi-succession-fixture.js";
import { StrigoiLegacyRetirement } from "../../src/orchestration/strigoi-legacy-retirement.js";
import { AgentControlService } from "../../src/orchestration/agent-control-service.js";
import { OrchestratorPeerService } from "../../src/orchestration/orchestrator-peer-service.js";
const fixtures: Awaited<ReturnType<typeof successionFixture>>[] = [];
afterEach(async () => { for (const f of fixtures.splice(0)) await f.close(); });
async function passiveRecovery() {
  const f = await successionFixture(); fixtures.push(f);
  f.delivery.needsAdoption.mockResolvedValue(false);
  f.emitExit(); await new Promise(r => setTimeout(r, 20));
  await f.runtime.lifecycle.reconcile();
  const state = await f.bindings.strigoi.read();
  expect(state.transition).toMatchObject({ phase: "adopting", adoptionDeferred: true });
  return f;
}
it("replaces an observed-dead deferred successor across restart, preserving packet evidence without inference", async () => {
  const f = await passiveRecovery(), before = await f.bindings.strigoi.read();
  const retired = before.activeBinding!.sessionId;
  f.emitExit(2); await new Promise(r => setTimeout(r, 20));
  await f.runtime.lifecycle.reconcile();
  const retry = await f.bindings.strigoi.read();
  expect(retry.transition!.nextAttemptAt).toBeDefined();
  await f.reconstruct(true); // new registry; only observed exit survives, no inherited runtime
  f.tick(1001); await f.drive(before.transition!.id);
  const after = await f.bindings.strigoi.read();
  expect(after.incarnation).toBe(3);
  expect(after.transition).toMatchObject({ phase: "adopting", adoptionDeferred: true, recoveryAttempts: 1 });
  expect(after.retainedSessionIds).toContain(retired);
  expect(after.successionHistory).toContainEqual(expect.objectContaining({ packet: before.latestPacket, supersededBy: expect.any(String) }));
  expect((after.continuityReceipts ?? []).filter(r => r.adoption)).toEqual([]);
  expect(f.submitted).toEqual([]);
  await expect(f.runtime.admission.run(retired, "mutate", async () => {})).rejects.toThrow();
  f.delivery.needsAdoption.mockResolvedValue(true);
  await f.drive(after.transition!.id);
  expect((await f.bindings.strigoi.read()).transition?.phase).toBe("complete");
  expect(f.submitted.map(t => t.kind)).toEqual(["adoption"]);
});
it("reports deferred recovery as held after packet review until admission opens", async () => {
  const f = await passiveRecovery();
  const { transition } = await f.bindings.strigoi.read();
  const { successor, packet } = transition!;
  expect((await f.runtime.lifecycle.inspect()).readiness).toBe("passive");
  await f.runtime.continuity.acknowledge({
    identity: successor!, packetHash: packet!.sha256, coverageId: packet!.coverageId,
    handledSourceIds: [], account: "Reviewed the fixture packet",
  }, "fixture-ack");
  expect(await f.runtime.lifecycle.inspect()).toMatchObject({ adoption: "acknowledged", readiness: "held" });
  await expect(f.runtime.admission.run(successor!.sessionId, "mutate", async () => {})).rejects.toThrow();
  expect(f.submitted).toEqual([]);
  f.delivery.needsAdoption.mockResolvedValue(true);
  await f.drive(transition!.id);
  expect(f.submitted.map(t => t.kind)).toEqual(["adoption"]);
  expect((await f.runtime.lifecycle.inspect()).readiness).toBe("ready");
});
it.each([false, true])("reconciles controlled recovery on exact completion without writing input (prior receipt %s)", async (legacy) => {
  const f = await passiveRecovery();
  const { transition: t } = await f.bindings.strigoi.read();
  f.setBoundary("busy");
  const started = { nativeSessionId: "native", providerTurnId: "foreground", occurredAt: new Date().toISOString(), kind: "task_started" as const };
  const activity = vi.fn<NonNullable<typeof f.turns.foregroundActivity>>().mockResolvedValue(started);
  f.turns.foregroundActivity = activity;
  const ack = { identity: t!.successor!, packetHash: t!.packet!.sha256, coverageId: t!.packet!.coverageId,
    handledSourceIds: [], account: "Reviewed the active checkpoint only" };
  if (legacy) {
    activity.mockResolvedValueOnce(undefined);
    await f.runtime.continuity.acknowledge(ack, "legacy-ack");
    await f.runtime.continuity.acknowledge(ack, "legacy-ack");
    const state = await f.bindings.strigoi.read();
    expect(state.transition?.foregroundAdoption).toBeUndefined();
    expect((await f.runtime.lifecycle.inspect()).readiness).toBe("held");
  }
  await f.runtime.continuity.acknowledge(ack, "interactive");
  await f.reconstruct();
  // The registry has a fake in-memory runtime. Verify the actual launch
  // entry points across recovery without starting any broker or CLI.
  const { registry, bindings, root: cwd } = f;
  const { admission: strigoi, manager } = f.runtime;
  const actorSessionId = t!.successor!.sessionId;
  const agent = new AgentControlService(registry, bindings, {} as never, undefined, { strigoi });
  const peer = new OrchestratorPeerService({ registry, bindings, manager, strigoi });
  const request = { actorSessionId, provider: "codex" as const, model: "gpt-5.6-sol", cwd };
  const worker = () => agent.startWorker({ ...request, prompt: "Fixture worker" });
  const orc = () => peer.create({ ...request, reason: "Fixture peer", approval: {
    kind: "per-create", quote: "Test fixture approval", channel: "terminal", grantedAt: new Date().toISOString(),
  } });
  const before = f.spawn.mock.calls.length;
  const grant = (await bindings.findBySessionId(actorSessionId))!.grant.capabilities;
  for (const launch of [worker, orc]) await expect(launch()).rejects.toThrow("STRIGOI_FROZEN");
  expect(f.spawn).toHaveBeenCalledTimes(before);
  f.delivery.needsAdoption.mockResolvedValue(true); // message queued by 501 while under human control
  if (legacy) f.setBoundary("safe"); // Operator detached, terminal became idle before native proof.
  const completed = { ...started, kind: "task_complete" as const, occurredAt: new Date().toISOString() };
  for (const other of [{providerTurnId:"other"}, {nativeSessionId:"other"}, {occurredAt:"2000-01-01T00:00:00.000Z"}]) {
    activity.mockResolvedValue({ ...completed, ...other });
    await f.drive(t!.id);
    expect((await f.runtime.lifecycle.inspect()).readiness).toBe("held");
    expect(f.submitted).toHaveLength(0);
  }
  activity.mockResolvedValue(completed);
  await f.drive(t!.id);
  const status = await f.runtime.lifecycle.inspect();
  expect(status.readiness).toBe("ready");
  expect(status.state.transition?.foregroundAdoption?.receiptId).toBe("interactive");
  expect(status.state.transition?.adoptionTurn).toBeUndefined();
  expect(f.submitted).toEqual([]);
  await expect(f.runtime.admission.run(t!.successor!.sessionId, "mutate", async () => "ok")).resolves.toBe("ok");
  await expect(worker()).resolves.toMatchObject({ provider: "codex" });
  await expect(orc()).resolves.toMatchObject({ outcome: "CREATED", grant });
  expect(f.spawn).toHaveBeenCalledTimes(before + 2);
  expect((await bindings.findBySessionId(actorSessionId))!.grant.capabilities).toEqual(grant);
});
it("releases a cancelled receipt for a fresh adoption without granting it readiness", async () => {
  const f = await passiveRecovery();
  const t = (await f.bindings.strigoi.read()).transition!;
  const started = { nativeSessionId: "native", providerTurnId: "cancelled-turn", kind: "task_started" as const,
    occurredAt: new Date().toISOString() };
  const activity = vi.fn<NonNullable<typeof f.turns.foregroundActivity>>().mockResolvedValue(started);
  f.turns.foregroundActivity = activity;
  await f.runtime.continuity.acknowledge({identity:t.successor!,packetHash:t.packet!.sha256,coverageId:t.packet!.coverageId,
    handledSourceIds:[],account:"Reviewed the checkpoint before cancellation"}, "cancelled-receipt");
  activity.mockResolvedValue({...started,kind:"turn_aborted",occurredAt:new Date().toISOString()});
  await f.drive(t.id);
  const state = await f.bindings.strigoi.read();
  expect(state.transition?.foregroundAdoption).toBeUndefined();
  expect(state.continuityReceipts?.some(r=>r.mutationId === "cancelled-receipt")).toBe(true);
  expect((await f.runtime.lifecycle.inspect()).readiness).not.toBe("ready");
  expect(f.submitted).toHaveLength(0);
  f.delivery.needsAdoption.mockResolvedValue(true);
  f.setBoundary("safe");
  await f.drive(t.id, 12);
  expect(f.submitted.map(m=>m.kind)).toEqual(["adoption"]);
  expect((await f.runtime.lifecycle.inspect()).readiness).toBe("ready");
});
it("unknown ownership or a stale generation never authorizes a replacement", async () => {
  const f = await passiveRecovery();
  await f.reconstruct(true); // fixture OS handle was not inherited; PID is not evidence
  await f.runtime.lifecycle.reconcile();
  const held = await f.bindings.strigoi.read();
  expect(held.hold?.code).toBe("successor-unavailable");
  expect(held.hold?.detail).toContain("legacy identities need operator reconciliation");
  expect(f.spawn).toHaveBeenCalledTimes(2); expect(f.submitted).toEqual([]);
});
it("uses an audited legacy receipt after restart for exactly one normal replacement and adoption", async () => {
  const f = await passiveRecovery(), before = await f.bindings.strigoi.read();
  const id = before.activeBinding!.sessionId;
  f.emitExit(2); await new Promise(r => setTimeout(r, 20));
  // Seed a historical catalog shape, without inventing a retirement marker.
  const record = f.registry.get(id);
  await f.sessions.put({ ...record, exitCode: -1, executionState: "cancelled", recoveryProcessGroup: undefined,
    codexActorMarker: true, launchRecord: { mode: "launch", transport: "pty", resolvedAt: record.createdAt,
      executable: "/node", args: ["/app/providers/codex/remote-mcp-launch.js", "--actor-session", id, "--remote", "unix://"],
      cwd: f.root, cyberdeckEnv: {}, inheritedEnvCount: 0, truncated: false } });
  await f.reconstruct(true); await f.runtime.lifecycle.reconcile();
  expect((await f.bindings.strigoi.read()).hold?.code).toBe("successor-unavailable");
  expect(f.spawn).toHaveBeenCalledTimes(2);
  await f.runtime.lifecycle.setDesired("suspended", "legacy-suspend");
  const service = new StrigoiLegacyRetirement({ repository: f.bindings.strigoi, bindings: f.bindings, registry: f.registry,
    probe: async () => ({ kind: "host-group-absent-and-managed-daemon-empty", observedAt: new Date().toISOString(),
      homeDirectory: "/managed", socketPath: "/socket", daemonPid: 1234, daemonIdentitySha256: "a".repeat(64) }) });
  const { proof: _proof, desired: _desired, requiresOperatorProvenanceConfirmation: _confirmation, ...identity } = await service.inspect();
  const receipt = await service.confirm({ ...identity, mutationId: "legacy-receipt", confirmHostPtyProvenance: true,
    confirmManagedDaemonProvenance: true, managedHome: "/managed", provenance: "Fixture operator audited the historical PTY and managed daemon home." });
  await f.reconstruct(true); await f.runtime.lifecycle.reconcile();
  expect(f.spawn).toHaveBeenCalledTimes(2);
  expect((await f.bindings.strigoi.read()).desired).toBe("suspended");
  await f.runtime.lifecycle.setDesired("enabled", "legacy-resume");
  await f.runtime.lifecycle.reconcile(); f.tick(1001); await f.runtime.lifecycle.reconcile();
  const recovered = await f.bindings.strigoi.read();
  expect(recovered.incarnation).toBe(3);
  expect(recovered.transition).toMatchObject({ phase: "adopting", adoptionDeferred: true });
  expect(recovered.legacyRetirements).toEqual([receipt]);
  expect(recovered.retainedSessionIds).toContain(id);
  expect(f.registry.get(id)).toMatchObject({ exitCode: -1 });
  expect(f.registry.get(id).recoveryProcessGroup).toBeUndefined();
  expect(f.spawn).toHaveBeenCalledTimes(3); expect(f.submitted).toEqual([]);
  f.delivery.needsAdoption.mockResolvedValue(true);
  await f.drive(recovered.transition!.id); await f.reconstruct(); await f.runtime.lifecycle.reconcile();
  expect((await f.bindings.strigoi.read()).transition?.phase).toBe("complete");
  expect(f.spawn).toHaveBeenCalledTimes(3);
  expect(f.submitted.map(t => t.kind)).toEqual(["adoption"]);
});
it("persists replacement retry limits and backoff through repeated reconstruction", async () => {
  const f = await passiveRecovery();
  for (let n = 0; n < 3; n++) {
    f.emitExit(n + 2); await new Promise(r => setTimeout(r, 20));
    await f.runtime.lifecycle.reconcile();
    const pending = await f.bindings.strigoi.read();
    const count = f.spawn.mock.calls.length;
    await f.reconstruct(true); await f.runtime.lifecycle.reconcile();
    expect(f.spawn).toHaveBeenCalledTimes(count);
    expect((await f.bindings.strigoi.read()).transition?.nextAttemptAt).toBe(pending.transition?.nextAttemptAt);
    f.tick(30001); await f.runtime.lifecycle.reconcile();
  }
  f.emitExit(5); await new Promise(r => setTimeout(r, 20));
  await f.runtime.lifecycle.reconcile();
  expect((await f.bindings.strigoi.read()).hold?.code).toBe("recovery-retries-exhausted");
  await f.reconstruct(true); await f.runtime.lifecycle.reconcile();
  expect(f.spawn).toHaveBeenCalledTimes(5); expect(f.submitted).toEqual([]);
});
it.each(["suspended", "disabled"] as const)("%s survives restart during replacement backoff", async desired => {
  const f = await passiveRecovery();
  f.emitExit(2); await new Promise(r => setTimeout(r, 20));
  await f.runtime.lifecycle.reconcile();
  await f.runtime.lifecycle.setDesired(desired, `operator:${desired}`);
  await f.reconstruct(true); f.tick(60000); await f.runtime.lifecycle.reconcile();
  expect((await f.bindings.strigoi.read()).desired).toBe(desired);
  expect(f.spawn).toHaveBeenCalledTimes(2); expect(f.submitted).toEqual([]);
});
it("activity recording failure cannot prevent durable recovery", async () => {
  const f = await passiveRecovery();
  vi.spyOn(f.activity, "append").mockRejectedValue(new Error("activity degraded"));
  f.emitExit(2); await new Promise(r => setTimeout(r, 20));
  await f.runtime.lifecycle.reconcile(); f.tick(1001); await f.runtime.lifecycle.reconcile();
  expect((await f.bindings.strigoi.read()).incarnation).toBe(3);
});

it.each(["before", "after"])("replays an interrupted replacement intent %s durable publication", async side => {
  const f = await passiveRecovery();
  f.emitExit(2); await new Promise(r => setTimeout(r, 20));
  await f.runtime.lifecycle.reconcile(); f.tick(1001);
  const original = vi.mocked(f.bindings.strigoi.compareAndSwap).getMockImplementation()!;
  let injected = false;
  vi.mocked(f.bindings.strigoi.compareAndSwap).mockImplementation(async (...args) => {
    if (!injected && args[2].transition?.expectedIncarnation === 2) {
      injected = true; if (side === "after") await original(...args); throw new Error("lost replacement intent response");
    }
    return original(...args);
  });
  await expect(f.runtime.lifecycle.reconcile()).rejects.toThrow("lost replacement intent response");
  await f.reconstruct(true); f.tick(30001); await f.runtime.lifecycle.reconcile();
  expect(injected).toBe(true);
  expect((await f.bindings.strigoi.read()).incarnation).toBe(3);
  expect(f.spawn).toHaveBeenCalledTimes(3); expect(f.submitted).toEqual([]);
});
