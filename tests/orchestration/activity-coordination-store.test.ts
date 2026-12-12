import { randomUUID } from "node:crypto";
import { mkdtemp, rm, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import { withActivitySink } from "../../src/orchestration/activity-sink.js";
import { activityCoordinationStore } from "../../src/orchestration/activity-coordination-store.js";
import { AgentActivityStore } from "../../src/persistence/agent-activity-store.js";
import { WorkerCoordinationStore } from "../../src/persistence/worker-coordination-store.js";
import { OwnershipSubjectSchema, StoredWorkerEventSchema } from "../../src/domain/worker-coordination.js";
import { createWorkerBudgetRecord, WorkerBudgetDeclarationSchema } from "../../src/domain/worker-budget.js";
import { WorkerHandoffSchema } from "../../src/domain/worker-handoff.js";
import type { CoordinationTransaction } from "../../src/domain/worker-coordination-state.js";
import { correlationIds, projectActivity } from "../../src/observability/activity-projection.js";
const roots: string[] = [];
afterEach(async () => { for (const root of roots.splice(0)) await rm(root, { recursive: true, force: true }); });
async function setup() {
  const root = await mkdtemp(join(tmpdir(), "cyberdeck-coordination-activity-")); roots.push(root);
  const activity = await AgentActivityStore.open(join(root, "activity"));
  const durable = new WorkerCoordinationStore(root);
  return { root, activity, durable, projected: activityCoordinationStore(durable, activity) };
}
function fixture() {
  const workerId = randomUUID(), sessionId = randomUUID(), now = new Date().toISOString();
  const actor = { controllerId: "controller:primary", familyId: "family:primary", scope: { kind: "fleet" as const, scopeId: "fleet" } };
  const recipient = { ...actor, controllerId: "controller:peer" };
  const subject = OwnershipSubjectSchema.parse({ schemaVersion: 1, subjectId: workerId, subjectKind: "worker",
    origin: { creatorControllerId: actor.controllerId, taskId: "fixture", threadId: "fixture", createdAt: now }, lifecycle: "working",
    resources: { sessionId, eventStreamId: workerId }, updatedAt: now,
    lease: { leaseId: randomUUID(), version: 2, state: "active", controller: recipient, issuedAt: now, renewedAt: now, expiresAt: now } });
  const report = StoredWorkerEventSchema.parse({ schemaVersion: 1, eventId: "worker-report:1", sequence: 1, workerId, taskId: "fixture",
    controllerLeaseVersion: 2, kind: "PROGRESS", severity: "info", interventionRequired: false,
    summary: "SYNTHETIC_COMPLETION_CLAIM", continuation: "continuing", timestamp: now, ordinal: 1, receivedAt: now,
    submissionHash: "a".repeat(64), state: "active" });
  const handoff = WorkerHandoffSchema.parse({ schemaVersion: 1, handoffId: randomUUID(), recipient, issuedBy: actor,
    recipientSessionId: randomUUID(), directive: "SYNTHETIC_DIRECTIVE", manifest: [{ workerId, taskId: "fixture", lifecycle: "working" }], issuedAt: now, state: "pending" });
  const audit = { auditId: randomUUID(), mutationId: "handoff-mutation", operation: "handoff" as const, subjectId: workerId,
    actor, occurredAt: now, reason: "SYNTHETIC_REASON", outcome: "TRANSFERRED" };
  const transaction: CoordinationTransaction = { subjects: [subject], audits: [audit], events: [report], handoffs: [handoff] };
  return { workerId, sessionId, now, subject, report, handoff, audit, transaction };
}

it("projects acknowledged reports and handoffs, with canonical actors and replay deduplication", async () => {
  const { root, activity, durable, projected } = await setup(), f = fixture();
  try {
    await projected.append(f.transaction);
    const first = await activity.readSession(f.sessionId, 0, 100);
    expect(first.map((event) => event.kind)).toEqual(["worker.control", "worker.report", "worker.handoff"]);
    expect(first[0]?.coordination?.actor).toEqual(f.audit.actor);
    expect(first[1]).toMatchObject({ provenance: "worker-report", outcome: "observed", sourceHash: f.report.submissionHash });
    expect(first.every((event) => event.workerId === f.workerId && event.sessionId === f.sessionId && event.generation === undefined)).toBe(true);
    expect(JSON.stringify(first)).not.toContain("SYNTHETIC_");
    await projected.append({ handoffs: [{ ...f.handoff, state: "acknowledged", acknowledgedAt: f.now }] });
    const before = await activity.readSession(f.sessionId, 0, 100);
    expect(before).toHaveLength(4);
    expect(before[3]).toMatchObject({ parentEventId: first[2]!.eventId, coordination: { state: "acknowledged" } });
    expect(correlationIds(projectActivity(before[3]!)).traceId).toBe(correlationIds(projectActivity(first[2]!)).traceId);
    expect((await durable.load()).handoffs[0]?.state).toBe("acknowledged");
    await activity.close();
    const reopened = await AgentActivityStore.open(join(root, "activity"));
    try {
      await activityCoordinationStore(new WorkerCoordinationStore(root), reopened).load();
      expect(await reopened.readSession(f.sessionId, 0, 100)).toEqual(before);
    } finally { await reopened.close(); }
  } catch (error) { await activity.close().catch(() => {}); throw error; }
});

it("repairs a crash after coordination commit, and recorder failure never rolls back authority", async () => {
  const { activity, durable } = await setup(), f = fixture();
  try {
    const append = vi.fn(async () => { throw new Error("DISK_FAILURE"); });
    const projected = activityCoordinationStore(durable, { append, read: async () => [], health: () => ({ degraded: true, dropped: 1, retained: 0 }) });
    await expect(projected.append(f.transaction)).resolves.toBeUndefined();
    expect((await durable.load()).subjects[0]?.lease.controller).toEqual(f.subject.lease.controller);
    expect(await activity.readSession(f.sessionId, 0, 100)).toEqual([]);
    await activityCoordinationStore(durable, activity).load();
    expect(await activity.readSession(f.sessionId, 0, 100)).toHaveLength(3);
    const never = vi.fn(activity.append.bind(activity));
    const refused = activityCoordinationStore({ load: () => durable.load(), append: async () => { throw new Error("COMMIT_FAILED"); } }, { ...activity, append: never, read: activity.read.bind(activity), health: activity.health.bind(activity) });
    await expect(refused.append(f.transaction)).rejects.toThrow("COMMIT_FAILED");
    expect(never).not.toHaveBeenCalled();
  } finally { await activity.close(); }
});

it("records a durable coverage gap instead of inventing a missing session mapping", async () => {
  const { activity, projected } = await setup(), f = fixture();
  try {
    await projected.append({ ...f.transaction, subjects: [{ ...f.subject, resources: { eventStreamId: f.workerId } }] });
    expect(await activity.read(f.workerId, 0, 100)).toEqual([]);
    expect(activity.health()).toMatchObject({ degraded: true, dropped: 3 });
  } finally { await activity.close(); }
});

it("keeps historical audits but skips only clock samples during activity recovery", async () => {
  const { activity, durable, projected } = await setup();
  try {
    for (const unit of ["wall-clock-ms", "tokens"] as const) {
      const f = fixture();
      const budget = createWorkerBudgetRecord(WorkerBudgetDeclarationSchema.parse({
        resource: "session", allocation: { unit, amount: 1_000 },
      }), f.now);
      await durable.append({ subjects: [{ ...f.subject, budget }], audits: [
        { ...f.audit, operation: "budget-observe", outcome: "OBSERVED" },
        { ...f.audit, auditId: randomUUID(), operation: "budget-enforce", outcome: "SOFT-NOTIFIED" },
      ] });
      const state = await projected.load();
      expect(state.audits.filter(a => a.subjectId === f.workerId)).toHaveLength(2);
      const events = await activity.readSession(f.sessionId, 0, 100);
      expect(events.map(e => e.coordination?.operation)).toEqual(
        unit === "wall-clock-ms" ? ["budget-enforce"] : ["budget-observe", "budget-enforce"],
      );
    }
  } finally { await activity.close(); }
});

it("skips verified prefixes through restart and prune, including slow reconciliation without the watermark", async () => {
  const { root, durable, activity } = await setup(), f = fixture();
  const path = join(root, "activity");
  const record = vi.fn(), sink = { record, health: () => ({}) };
  await durable.append(f.transaction);
  await activityCoordinationStore(durable, withActivitySink(activity, sink)).load();
  const initial = await activity.read(f.workerId);
  expect(initial).toHaveLength(3);
  expect(record).toHaveBeenCalledTimes(3);
  await activity.close();
  const store = await AgentActivityStore.open(path, { maxBytes: 2 ** 20, maxAgeMs: 1, now: () => Date.now() + 10_000 });
  await store.pin(f.workerId, true);
  const marker = { ...initial[0]!, sourceKey: "marker", eventId: randomUUID(), runId: randomUUID() };
  await store.append(marker);
  expect(store.health()).toMatchObject({ retained: 4, dropped: 0 });
  await store.pin(f.workerId, false);
  await store.append({ ...marker, sourceKey: "marker-2" });
  expect(store.health()).toMatchObject({ retained: 1, dropped: 4 });
  await store.close();

  const reopened = await AgentActivityStore.open(path);
  const capture = vi.spyOn(reopened, "capture");
  await activityCoordinationStore(durable, withActivitySink(reopened, sink)).load();
  expect(capture).not.toHaveBeenCalled();
  expect(await reopened.read(f.workerId)).toEqual([]);
  expect(record).toHaveBeenCalledTimes(3);
  const late = { ...f.audit, occurredAt: "2001-01-01T00:00:00.000Z", auditId: randomUUID() };
  await durable.append({ audits: [late] });
  await activityCoordinationStore(durable, withActivitySink(reopened, sink)).load();
  expect(capture).toHaveBeenCalledTimes(1);
  expect(await reopened.read(f.workerId)).toMatchObject([{ sequence: 6, occurredAt: late.occurredAt }]);
  await reopened.close();

  await rm(join(path, "activity-projection.json"));
  await writeFile(join(path, "activity-index.sqlite"), "corrupt disposable index");
  const recovery = await AgentActivityStore.open(path);
  try {
    await activityCoordinationStore(durable, withActivitySink(recovery, sink)).load();
    expect(recovery.health()).toMatchObject({ dropped: 4, retained: 2 });
    expect(record).toHaveBeenCalledTimes(4);
    await expect(recovery.append(initial[1]!)).rejects.toThrow("ACTIVITY_SOURCE_RETIRED");
    await expect(recovery.append({ ...initial[1]!, sourceHash: "b".repeat(64) })).rejects.toThrow("ACTIVITY_ATTRIBUTION_CONFLICT");
  } finally { await recovery.close(); }
});

it("repairs only the missing projection after a mid-replay failure without re-exporting hits", async () => {
  const { root, activity, durable } = await setup(), f = fixture();
  await durable.append(f.transaction);
  const original = activity.capture.bind(activity);
  vi.spyOn(activity, "capture").mockImplementation((input, skip) =>
    input.kind === "worker.report" ? Promise.reject(new Error("ENOSPC")) : original(input, skip));
  const record = vi.fn(), sink = { record, health: () => ({}) };
  await activityCoordinationStore(durable, withActivitySink(activity, sink)).load();
  expect(record.mock.calls.map(([e]) => e.kind)).toEqual(["worker.control", "worker.handoff"]);
  expect((await activity.restoreProjection()).prefix).toBeUndefined();
  await activity.close();
  const recovered = await AgentActivityStore.open(join(root, "activity"));
  try {
    const projected = activityCoordinationStore(durable, withActivitySink(recovered, sink));
    await projected.load();
    expect(record.mock.calls.map(([e]) => e.kind)).toEqual(["worker.control", "worker.handoff", "worker.report"]);
    const capture = vi.spyOn(recovered, "capture");
    await projected.load();
    expect(capture).not.toHaveBeenCalled();
    await projected.append({ events: [f.report] });
    expect(record).toHaveBeenCalledTimes(3);
    expect((await recovered.read(f.workerId)).map(e => e.sequence)).toEqual([1, 2, 3]);
  } finally { await recovered.close(); }
});

it("reconciles an interior authority replacement, detects hash conflict and retains the prior checkpoint", async () => {
  const { activity, durable } = await setup(), f = fixture();
  const other = { ...f.report, eventId: "another-report", ordinal: 2, sequence: 2 };
  await durable.append({ ...f.transaction, events: [f.report, other] });
  const state = await durable.load();
  const record = vi.fn(), sink = { record, health: () => ({}) };
  const projected = activityCoordinationStore({ load: async () => state, append: async () => {} }, withActivitySink(activity, sink));
  try {
    await projected.load();
    const prefix = (await activity.restoreProjection()).prefix;
    expect(prefix).toBeDefined();
    state.events[0] = { ...f.report, submissionHash: "f".repeat(64) };
    await projected.load();
    expect(activity.health()).toMatchObject({ retained: 4, dropped: 1 });
    expect((await activity.restoreProjection()).prefix).toBe(prefix);
    expect(record).toHaveBeenCalledTimes(4);
    state.events[0] = { ...f.report, eventId: "replacement" };
    await projected.load();
    expect((await activity.restoreProjection()).prefix).not.toBe(prefix);
    expect(record).toHaveBeenCalledTimes(5);
    expect(record.mock.calls.at(-1)?.[0].coordination.reportId).toBe("replacement");
    state.events[0] = { ...f.report, state: "acknowledged", resolvedAt: f.now };
    await projected.load();
    expect(record).toHaveBeenCalledTimes(6);
    expect(record.mock.calls.at(-1)?.[0].coordination.state).toBe("acknowledged");
  } finally { await activity.close(); }
});

it("rejects a stale projection hint after the local journal is replaced", async () => {
  const { activity, durable, root } = await setup(), f = fixture();
  await durable.append(f.transaction);
  await activityCoordinationStore(durable, activity).load();
  await activity.close();
  const directory = join(root, "activity"), path = join(directory, "activity.jsonl");
  const lines = (await readFile(path, "utf8")).trim().split("\n");
  await writeFile(path, [lines[0], lines[2], ""].join("\n"));
  const store = await AgentActivityStore.open(directory);
  try {
    expect((await store.restoreProjection()).prefix).toBeUndefined();
    await activityCoordinationStore(durable, store).load();
    expect((await store.read(f.workerId)).map(e => e.sequence)).toEqual([1, 3, 4]);
  } finally { await store.close(); }
});

it("counts a missing mapping once across restart and captures the source when attribution becomes available", async () => {
  const { root, projected, activity, durable } = await setup(), f = fixture();
  await projected.append({ ...f.transaction, subjects: [{ ...f.subject, resources: { eventStreamId: f.workerId } }] });
  await activity.close();
  const recovered = await AgentActivityStore.open(join(root, "activity"));
  try {
    const replay = activityCoordinationStore(durable, recovered);
    await replay.load();
    expect(recovered.health()).toMatchObject({ dropped: 3, retained: 0 });
    await durable.append({ subjects: [f.subject] });
    await replay.load();
    expect(recovered.health()).toMatchObject({ dropped: 3, retained: 3 });
  } finally { await recovered.close(); }
});

it("revalidates a live recorder's watermark after external tail replacement", async () => {
  const { activity, durable, root } = await setup(), f = fixture();
  const projected = activityCoordinationStore(durable, activity);
  try {
    await durable.append(f.transaction);
    await projected.load();
    const path = join(root, "activity", "activity.jsonl");
    const rows = (await readFile(path, "utf8")).trim().split("\n");
    await writeFile(path, [rows[0], rows[2], ""].join("\n"));
    await projected.load();
    expect((await activity.read(f.workerId)).map(e => e.kind)).toEqual(["worker.control", "worker.handoff", "worker.report"]);
    expect(activity.health()).toMatchObject({ uncertain: false, retained: 3 });
  } finally { await activity.close(); }
});

it("reconciles a skipped audit when queued recovery invalidates its proof before the next capture", async () => {
  const { root, durable, activity, projected } = await setup(), f = fixture();
  const directory = join(root, "activity"), second = { ...f.audit, auditId: randomUUID() };
  const ids = [f.audit.auditId, second.auditId].sort();
  try {
    await durable.append({ subjects: [f.subject], audits: [f.audit] });
    await projected.load();
    await durable.append({ audits: [second] });
    const recorder = withActivitySink(activity), capture = recorder.capture!;
    const attempted: string[] = [];
    let failure: unknown;
    recorder.capture = async (input, skip) => {
      attempted.push(input.coordination!.auditId!);
      if (attempted.length === 1) {
        await writeFile(join(directory, "activity.jsonl"), "");
        // Poison the queue after the wrapper verified A. B's own operation will rebuild.
        await activity.append({ ...input, eventId: randomUUID(), sourceKey: "unrelated" })
          .catch(error => { failure = error; });
      }
      return capture(input, skip);
    };
    await activityCoordinationStore(durable, recorder).load();
    expect(attempted[0]).toBe(second.auditId);
    expect(failure).toMatchObject({ message: "ACTIVITY_JOURNAL_CHANGED" });
    expect.soft((await activity.read(f.workerId)).map(e => e.coordination?.auditId).sort()).toEqual(ids);
  } finally { await activity.close(); }
  const reopened = await AgentActivityStore.open(directory);
  try {
    const capture = vi.spyOn(reopened, "capture");
    await activityCoordinationStore(durable, reopened).load();
    expect(capture).not.toHaveBeenCalled();
    expect((await reopened.read(f.workerId)).map(e => e.coordination?.auditId).sort()).toEqual(ids);
  } finally { await reopened.close(); }
});

it.each(["retained", "retired"])("refuses to checkpoint an operation change against a %s audit", async state => {
  const { root, durable, activity, projected } = await setup(), f = fixture();
  const directory = join(root, "activity"), checkpoint = join(directory, "activity-projection.json");
  await durable.append({ subjects: [f.subject], audits: [{ ...f.audit, operation: "renew" }] });
  await projected.load();
  const original = await activity.read(f.workerId), prefix = await readFile(checkpoint, "utf8");
  expect(original[0]?.coordination?.operation).toBe("renew");
  await activity.close();
  if (state === "retired") {
    const prune = await AgentActivityStore.open(directory, {
      maxAgeMs: 1, maxBytes: 2 ** 20, now: () => Date.now() + 10_000,
    });
    try {
      await prune.append({ ...original[0]!, sourceKey: "marker", eventId: randomUUID(), runId: randomUUID() });
      expect(prune.health().dropped).toBe(1);
    } finally { await prune.close(); }
  }
  const authority = await durable.load();
  authority.audits[0] = f.audit; // same key, actor, time, session and worker.control kind, now handoff
  const reopened = await AgentActivityStore.open(directory);
  try {
    const before = reopened.health().dropped, capture = vi.spyOn(reopened, "capture");
    const replay = activityCoordinationStore({ load: async () => authority, append: async () => {} }, reopened);
    await replay.load();
    expect.soft(reopened.health()).toMatchObject({ degraded: true, dropped: before + 1 });
    expect.soft(await readFile(checkpoint, "utf8")).toBe(prefix);
    await replay.load();
    expect(capture).toHaveBeenCalledTimes(2);
    expect(await reopened.read(f.workerId)).toEqual(state === "retained" ? original : []);
  } finally { await reopened.close(); }
});

it("degrades when a missing-session gap cannot fit and retries it once after restart", async () => {
  const { root, durable, activity } = await setup(), f = fixture();
  const directory = join(root, "activity"), maxBytes = 65_536;
  const frameBytes = maxBytes - activity.health().indexBytes - 16;
  await activity.close();
  await durable.append({ subjects: [{ ...f.subject, resources: { eventStreamId: f.workerId } }], audits: [f.audit] });
  const frame = JSON.stringify({ schemaVersion: 1, sequence: 1, eventId: randomUUID(), sourceKey: "filler",
    workerId: f.workerId, runId: f.workerId, sessionId: f.sessionId, observedAt: f.now, kind: "worker.control",
    provenance: "broker", coverage: "complete-for-source", operation: "control", outcome: "observed" });
  await writeFile(join(directory, "activity.jsonl"), frame.padEnd(frameBytes - 1) + "\n");
  const full = await AgentActivityStore.open(directory, { maxBytes, maxAgeMs: 60_000 });
  try {
    expect(full.health().indexBytes + full.health().journalBytes).toBe(maxBytes - 16);
    const replay = activityCoordinationStore(durable, full);
    await replay.load();
    expect(full.health()).toMatchObject({ degraded: true, pendingGap: true, dropped: 0 });
    await replay.load();
    await expect(readFile(join(directory, "activity-projection.json"))).rejects.toMatchObject({ code: "ENOENT" });
  } finally { await full.close(); }
  const recovered = await AgentActivityStore.open(directory);
  try {
    expect(recovered.health()).toMatchObject({ degraded: true, pendingGap: true, dropped: 0 });
    const replay = activityCoordinationStore(durable, recovered);
    await replay.load();
    await replay.load();
    expect(recovered.health()).toMatchObject({ degraded: true, dropped: 1, retained: 1, uncertain: false, pendingGap: false });
    expect((await readFile(join(directory, "activity-retired.bin"))).length).toBe(64);
    expect((await recovered.restoreProjection()).prefix).toBeDefined();
  } finally { await recovered.close(); }
});

it("replays 8192 verified audits after restart with zero captures and exports", async () => {
  const root = await mkdtemp(join(tmpdir(), "activity-replay-"));
  roots.push(root);
  const f = fixture(), count = 8192;
  const audits = Array.from({ length: count }, () => ({ ...f.audit, auditId: randomUUID() }));
  const state = { subjects: [f.subject], audits, events: [], handoffs: [], receipts: [], checkpoints: [], liveness: [] };
  const authority = { load: async () => state, append: async () => {} };
  // Seed the exact legacy projection, avoiding thousands of individual fixture fsyncs.
  const lines: string[] = [];
  await activityCoordinationStore(authority, {
    append: async input => {
      const row = { ...input, sequence: lines.length + 1 };
      lines.push(JSON.stringify(row));
      return row;
    },
    read: async () => [], health: () => ({ degraded: false, dropped: 0, retained: lines.length }),
  }).load();
  expect(lines).toHaveLength(count);
  await writeFile(join(root, "activity.jsonl"), lines.join("\n") + "\n");
  const record = vi.fn();
  for (const restart of [false, true]) {
    const activity = await AgentActivityStore.open(root);
    try {
      const capture = vi.spyOn(activity, "capture");
      const projected = activityCoordinationStore(authority, withActivitySink(activity, { record, health: () => ({}) }));
      const start = performance.now();
      await projected.load();
      const elapsed = performance.now() - start;
      expect(capture).toHaveBeenCalledTimes(restart ? 0 : count);
      expect(record).not.toHaveBeenCalled();
      expect(activity.health()).toMatchObject({ retained: count, dropped: 0, degraded: false });
      if (process.env.W9_METRICS) console.log({ restart, elapsed, captures: capture.mock.calls.length, ...activity.health() });
    } finally { await activity.close(); }
  }
}, 60_000);
