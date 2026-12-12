import { afterEach, describe, expect, it, vi } from "vitest";
import { WorkerCoordinationService } from "../../src/broker/worker-coordination.js";
import type { StoredWorkerEvent } from "../../src/domain/worker-coordination.js";
import { captureAttentionSources } from "../../src/orchestration/orchestrator-attention-source.js";
import { projectWaitInterventions } from "../../src/orchestration/worker-intervention-wait.js";
import { NOW, OTHER, WORKER, attentionHarness, cleanupAttentionHarnesses } from "../support/attention-harness.js";

afterEach(cleanupAttentionHarnesses);

function report(workerId: string, ordinal: number, extra: Partial<StoredWorkerEvent> = {}): StoredWorkerEvent {
  return {
    workerId, ordinal, eventId: `event-${ordinal}`, taskId: "attention-test", sequence: ordinal, schemaVersion: 1,
    controllerLeaseVersion: 1, kind: "RISK", severity: "info", interventionRequired: false, summary: "review",
    changedAssumptions: [], evidenceRefs: ["private"], continuation: "continuing", timestamp: NOW, receivedAt: NOW,
    submissionHash: "a".repeat(64), state: "active", ...extra,
  };
}

async function fixture(events: StoredWorkerEvent[]) {
  const f = await attentionHarness();
  const armed = await f.attention.arm(f.request({
    targets: [WORKER, OTHER].map((sessionId) => ({ sessionId, completionTarget: 1 })),
  }));
  f.attention.stop();
  const append = vi.fn(async () => {});
  const coordination = new WorkerCoordinationService({
    now: () => NOW,
    store: {
      load: async () => ({ subjects: f.coordination.listSubjects(), events, checkpoints: [],
        audits: [], liveness: [], handoffs: [], receipts: [] }),
      append,
    },
  });
  await coordination.initialize();
  return { armed, append, options: { registry: f.registry, transcripts: f.transcripts, coordination } };
}

describe("non-consuming indexed worker report reads", () => {
  it("shares the first display page, scans past its budget, and retains the 20-page backlog cap", async () => {
    const { armed, options, append } = await fixture([
      ...Array.from({ length: 47 }, (_, i) => report(WORKER, i + 1)),
      ...Array.from({ length: 1_001 }, (_, i) => report(OTHER, 48 + i,
        i === 999 ? { kind: "DECISION_REQUEST", continuation: "awaiting-response" } : {})),
    ]);
    const pages = vi.spyOn(options.coordination, "projectEvents");
    const first = await captureAttentionSources(options, armed);
    expect(pages).toHaveBeenCalledTimes(21);
    expect(first.workers.map((worker) => worker.reports.length)).toEqual([47, 3]);
    expect(first.received.map((point) => point.eventOrdinal)).toEqual([47, 50]);
    expect(first.captured.map((point) => point.eventOrdinal)).toEqual([47, 1_048]);
    expect(first.signals[1]).toEqual({ sessionId: OTHER, intervention: true, blocked: true, backlog: true });
    expect(first.workers[1]!.moreReports).toBe(true);
    expect(await captureAttentionSources(options, armed)).toEqual(first);
    expect(armed.coverage.consumed).toEqual([]);

    const next = await captureAttentionSources(options, {
      ...armed, coverage: { ...armed.coverage, captured: first.captured, consumed: first.received },
    });
    expect(next.workers[0]!.reports).toEqual([]);
    expect(next.workers[1]!.reports[0]!.ordinal).toBe(51);
    expect(next.signals[1]!.backlog).toBe(false);
    expect(append).not.toHaveBeenCalled();
  });

  it("checks interventions even with no display slots and never reads a lost lease", async () => {
    const { armed, options, append } = await fixture([
      ...Array.from({ length: 50 }, (_, i) => report(WORKER, i + 1)),
      report(OTHER, 51, { interventionRequired: true, continuation: "blocked" }),
    ]);
    const held = await captureAttentionSources(options, armed);
    expect(held.workers[1]!.reports).toEqual([]);
    expect(held.signals[1]).toMatchObject({ intervention: true, blocked: true });
    const pages = vi.spyOn(options.coordination, "projectEvents");
    const lost = await captureAttentionSources(options, {
      ...armed, authorities: armed.authorities.map((authority) => authority.sessionId === OTHER
        ? { ...authority, leaseVersion: authority.leaseVersion + 1 } : authority),
    });
    expect(pages).toHaveBeenCalledOnce();
    expect(lost.workers[1]).toMatchObject({ supervision: "lost", reports: [] });
    expect(lost.signals[1]).toMatchObject({ intervention: false, blocked: false, backlog: false });
    expect(append).not.toHaveBeenCalled();
  });

  it("limits waits to 16 ordered unresolved exceptions or decisions across session aliases", async () => {
    const { options: { coordination }, append } = await fixture([
      report(WORKER, 1, { kind: "EXCEPTION", state: "closed" }),
      report(OTHER, 2, { kind: "RISK", interventionRequired: true }),
      ...Array.from({ length: 17 }, (_, i) => report(i % 2 ? WORKER : OTHER, i + 3,
        { kind: i % 2 ? "DECISION_REQUEST" : "EXCEPTION" })),
    ]);
    const source = {
      listSubjects: () => coordination.listSubjects().map((subject) => subject.subjectId === WORKER
        ? { ...subject, resources: { ...subject.resources, sessionId: "session-alias" } } : subject),
      projectEvents: coordination.projectEvents.bind(coordination),
    };
    const targets = ["session-alias", OTHER, OTHER];
    const page = projectWaitInterventions(source, targets)!;
    expect(page.truncated).toBe(true);
    expect(page.events.map((event) => event.sequence)).toEqual(Array.from({ length: 16 }, (_, i) => i + 3));
    expect(page.events[0]).not.toHaveProperty("submissionHash");
    expect(page.events[0]).not.toHaveProperty("evidenceRefs");
    expect(projectWaitInterventions(source, targets)).toEqual(page);
    expect(projectWaitInterventions(source, [OTHER])!.truncated).toBe(false);
    expect(projectWaitInterventions(source, ["unknown"])).toBeUndefined();
    expect(projectWaitInterventions(source, [])).toBeUndefined();
    expect(append).not.toHaveBeenCalled();
  });
});
