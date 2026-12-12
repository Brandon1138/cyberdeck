import { randomUUID } from "node:crypto";
import { appendFile, mkdtemp, open, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import { WorkerCoordinationService, type RegisterSubjectInput } from "../../src/broker/worker-coordination.js";
import { orchestratorController } from "../../src/domain/orchestrator.js";
import { StoredWorkerEventSchema } from "../../src/domain/worker-coordination.js";
import * as privateFiles from "../../src/persistence/private-files.js";
import { composeStrigoiEvidence } from "../../src/persistence/strigoi-evidence-runtime.js";
import { WorkerCoordinationStore } from "../../src/persistence/worker-coordination-store.js";
import { actor, at, deferred, fixture, target } from "../orchestration/strigoi-admission-fixture.js";

const roots: string[] = [];
afterEach(async () => {
  vi.restoreAllMocks();
  for (const root of roots.splice(0)) await rm(root, { recursive: true, force: true });
});

const resident = orchestratorController(fixture().state().activeBinding!);
const other = { ...resident, controllerId: "other", familyId: "other" };

async function setup() {
  const root = await mkdtemp(join(tmpdir(), "strigoi-relevance-"));
  roots.push(root);
  const evidence = composeStrigoiEvidence(root);
  await evidence.orchestratorStore.strigoi.compareAndSwap(0, "activate", fixture().state());
  const store = new WorkerCoordinationStore(root, { checkpointBytes: Number.MAX_SAFE_INTEGER });
  const service = new WorkerCoordinationService({ store, now: () => at });
  await service.initialize();
  return { evidence, store, service };
}

function registration(sessionId: string): RegisterSubjectInput {
  return {
    subjectId: randomUUID(), mutationId: randomUUID(), actor: other, controller: resident,
    origin: { creatorControllerId: other.controllerId, taskId: "task", threadId: sessionId, createdAt: at },
    lifecycle: "working", resources: { sessionId, eventStreamId: "events" }, reason: "test",
  };
}

function threadEvent(sessionId: string) {
  return { id: randomUUID(), sessionId, cursor: 1, occurredAt: at, kind: "turn" as const, source: "provider" as const, data: {} };
}

it.each([0, 32])("checks live events without any coordination reads after recovery (+%i MiB)", async (mib) => {
  const { evidence, store, service } = await setup();
  const subject = registration(target);
  const registrationResult = await service.registerSubject(subject);
  const file = await open(store.path, "a");
  try {
    for (let i = 0; i < mib; i++) {
      const line = JSON.stringify({ schemaVersion: 1, recordType: "worker-coordination.transaction",
        transactionId: randomUUID(), persistedAt: at });
      await file.writeFile(line.padEnd(1024 * 1024 - 1) + "\n");
    }
  } finally { await file.close(); }
  expect((await stat(store.path)).size).toBeGreaterThan(mib * 1024 * 1024);
  const recovered = new WorkerCoordinationService({ store, now: () => at });
  await recovered.initialize();
  evidence.sources.attachRelevance(recovered);
  const reads = [
    vi.spyOn(WorkerCoordinationStore.prototype, "readEvidence"),
    vi.spyOn(WorkerCoordinationStore.prototype, "readEvidenceFor"),
    vi.spyOn(WorkerCoordinationStore.prototype, "hasEvidenceOwnership"),
    vi.spyOn(WorkerCoordinationStore.prototype, "load"),
    vi.spyOn(recovered, "listSubjects"),
  ];
  const checks = vi.spyOn(recovered, "hasEvidenceOwnership");
  for (let i = 0; i < 8; i++) {
    await recovered.renew({
      selector: { scope: "single", subjectId: subject.subjectId }, actor: resident, controller: resident,
      mutationId: randomUUID(), leaseToken: registrationResult.outcomes[0]!.leaseToken!, reason: "heartbeat",
    });
    await evidence.sources.event(threadEvent(randomUUID()));
  }
  const relevant = threadEvent(target);
  await evidence.sources.event(relevant);
  expect(checks).toHaveBeenCalledTimes(9);
  await evidence.transcriptContinuity.event(threadEvent(randomUUID()));
  for (const read of reads) expect(read).not.toHaveBeenCalled();
  expect((await evidence.archive.list()).map(ref => ref.id)).toEqual([`thread:${relevant.id}`]);
});

it("does not publish an unwritten registration", async () => {
  const { evidence, store, service } = await setup();
  evidence.sources.attachRelevance(service);
  const subject = registration(target);
  vi.spyOn(store, "append").mockRejectedValueOnce(new Error("sync failed"));
  await expect(service.registerSubject(subject)).rejects.toThrow("sync failed");
  expect(await evidence.sources.relevant([target])).toBe(false);
  expect(service.getSubject(subject.subjectId)).toBeUndefined();
});

it.each(["waiting", "later"])("captures a %s turn after coordination close rejects a synced registration", async timing => {
  const { evidence, store, service } = await setup();
  evidence.sources.attachRelevance(service);
  const subject = registration(target), event = threadEvent(target);
  const closed = deferred(), release = deferred(), checking = deferred();
  const openAppend = privateFiles.openPrivateAppendFile;
  vi.spyOn(privateFiles, "openPrivateAppendFile").mockImplementationOnce(async path => {
    expect(path).toBe(store.path);
    const handle = await openAppend(path), close = handle.close.bind(handle);
    vi.spyOn(handle, "close").mockImplementationOnce(async () => {
      await close();
      closed.resolve();
      await release.promise;
      throw new Error("close EIO");
    });
    return handle;
  });
  const registrationFailure = expect(service.registerSubject(subject)).rejects.toThrow("close EIO");
  await closed.promise;
  const check = service.hasEvidenceOwnership.bind(service);
  vi.spyOn(service, "hasEvidenceOwnership").mockImplementationOnce((...args) => {
    const result = check(...args);
    checking.resolve();
    return result;
  });
  const waiting = timing === "waiting" ? evidence.transcriptContinuity.event(event) : undefined;
  if (waiting) await checking.promise;
  release.resolve();
  await registrationFailure;
  await (waiting ?? evidence.transcriptContinuity.event(event));
  expect(service.getSubject(subject.subjectId)).toBeUndefined();
  expect(await store.hasEvidenceOwnership([target], resident.controllerId)).toBe(true);
  expect((await evidence.archive.list()).map(ref => ref.id)).toEqual([`thread:${event.id}`]);
});

it("indexes committed subjects by resource session, including shared sessions, creators and transfers", async () => {
  const { evidence, service } = await setup();
  evidence.sources.attachRelevance(service);
  const subject = registration(target);
  const result = await service.registerSubject(subject);
  await service.registerSubject({ ...registration(target), controller: other });
  expect(await evidence.sources.relevant([subject.subjectId])).toBe(false);
  expect(await evidence.sources.relevant([randomUUID(), target])).toBe(true);
  await service.transfer({
    selector: { scope: "single", subjectId: subject.subjectId }, actor: resident, controller: resident,
    mutationId: randomUUID(), leaseToken: result.outcomes[0]!.leaseToken!, newController: other, reason: "move",
  });
  expect(await evidence.sources.relevant([target])).toBe(false);
  await service.registerSubject({ ...registration(target), controller: other,
    origin: { ...subject.origin, creatorControllerId: resident.controllerId } });
  expect(await evidence.sources.relevant([target])).toBe(true);
});

it("retains durable ownership and corruption checks for standalone reads, deletion and capture", async () => {
  const { evidence, store, service } = await setup();
  const writer = new WorkerCoordinationService({ store, now: () => at });
  await writer.initialize();
  await writer.registerSubject(registration(target));
  expect(await evidence.sources.relevant([target])).toBe(true);
  evidence.sources.attachRelevance(service);
  await expect(evidence.beforeDelete(target)).rejects.toThrow("STRIGOI_EVIDENCE_REFERENCED");
  await appendFile(store.path, "broken\n");
  await expect(evidence.beforeDelete(target)).rejects.toMatchObject({ code: "STORE_CORRUPT" });
  await expect(evidence.sources.capture(fixture().state())).rejects.toMatchObject({ code: "STORE_CORRUPT" });
});

it("joins only selected worker events in ordinal order, including audit-only and sessionless subjects", async () => {
  const { evidence, store, service } = await setup();
  evidence.sources.attachRelevance(service);
  const audited = registration(target), sessionless = registration(randomUUID()), unrelated = registration(randomUUID());
  await service.registerSubject({ ...audited, actor: resident, controller: other });
  await service.registerSubject({ ...sessionless, controller: other, resources: { eventStreamId: "sessionless" },
    origin: { ...sessionless.origin, creatorSessionId: actor } });
  await service.registerSubject({ ...unrelated, controller: other });
  const event = (workerId: string, ordinal: number) => StoredWorkerEventSchema.parse({
    schemaVersion: 1, eventId: `event-${ordinal}`, workerId, ordinal, sequence: 1, taskId: "task",
    controllerLeaseVersion: 1, kind: "PROGRESS", severity: "info", interventionRequired: false,
    summary: "working", continuation: "continuing", timestamp: at, receivedAt: at,
    submissionHash: "0".repeat(64), state: "active",
  });
  await store.append({ events: [event(audited.subjectId, 3), event(unrelated.subjectId, 2), event(sessionless.subjectId, 1)] });
  const refs = await evidence.sources.capture(fixture().state());
  expect(refs.map(ref => [ref.id, ref.sessionIds])).toEqual([
    [`ownership:${audited.subjectId}`, [target]], [`ownership:${sessionless.subjectId}`, []],
    [`event:${sessionless.subjectId}:event-1`, []], [`event:${audited.subjectId}:event-3`, [target]],
  ]);
});

it("waits for durable ownership publication during post-commit activity and supports reentry", async () => {
  const { evidence, store, service } = await setup();
  evidence.sources.attachRelevance(service);
  const subject = registration(target), written = deferred(), release = deferred(), checking = deferred();
  const append = store.append.bind(store);
  vi.spyOn(store, "append").mockImplementationOnce(async transaction => {
    await append(transaction);
    written.resolve();
    await release.promise;
  });
  const register = service.registerSubject(subject);
  await written.promise;
  const check = service.hasEvidenceOwnership.bind(service);
  vi.spyOn(service, "hasEvidenceOwnership").mockImplementationOnce((...args) => {
    checking.resolve();
    return check(...args);
  });
  const event = threadEvent(target);
  const capture = evidence.sources.event(event);
  await checking.promise;
  release.resolve();
  const result = await register;
  await capture;
  expect((await evidence.archive.list()).map(ref => ref.id)).toEqual([`thread:${event.id}`]);
  const outcome = result.outcomes[0]!;
  await expect(service.withInstructionAuthority(subject.subjectId, resident, outcome.leaseToken!,
    service.getSubject(subject.subjectId)!.lease.version, () => check([target], resident.controllerId))).resolves.toBe(true);
});
