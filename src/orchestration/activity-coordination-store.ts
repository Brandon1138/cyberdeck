import { createHash } from "node:crypto";
import type { WorkerCoordinationRepository } from "../broker/worker-coordination-ports.js";
import type { CoordinationTransaction } from "../domain/worker-coordination-state.js";
import type { OwnershipSubject } from "../domain/worker-coordination.js";
import type { ActivityInput } from "../domain/agent-activity.js";
import { z } from "zod";
import type { ProjectionRecorder } from "./activity-sink.js";

const boundary = z.object({ count: z.number().int().nonnegative(), hash: z.string() });
const watermark = z.object({ version: z.literal(2), audits: boundary, events: boundary, handoffs: boundary });
type Boundary = z.infer<typeof boundary>;

/** The repository supplies reconstructed state, not a byte cursor. Verify each ordered prefix
 * independently. Replacing an interior row, resolving a report in place or changing attribution
 * invalidates that prefix even when its count and last ID are unchanged. */
function verify<T>(rows: readonly T[], prior: Boundary | undefined, fields: (row: T) => unknown) {
  const hash = createHash("sha256");
  let skip = 0;
  for (let i = 0; i < rows.length; i++) {
    hash.update(JSON.stringify(fields(rows[i]!))).update("\n");
    if (prior?.count === i + 1 && prior.hash === hash.copy().digest("hex")) skip = prior.count;
  }
  return { skip, next: { count: rows.length, hash: hash.digest("hex") } };
}

function digest(value: string): string { return createHash("sha256").update(value).digest("hex"); }
function eventId(key: string): string {
  const hash = digest(key);
  return `${hash.slice(0, 8)}-${hash.slice(8, 12)}-8${hash.slice(13, 16)}-a${hash.slice(17, 20)}-${hash.slice(20, 32)}`;
}
/** Post-commit projection only. The repository retains the sole atomic authority transaction.
 * Replay repairs the commit-to-activity crash window using stable source keys, without resubmitting
 * any mutation or deriving a controller. Reports remain worker claims, never verified outcomes.
 */
export function activityCoordinationStore(store: WorkerCoordinationRepository, activity: ProjectionRecorder): WorkerCoordinationRepository {
  const live = new Map<string, OwnershipSubject>();
  async function project(transaction: CoordinationTransaction, snapshot?: ReadonlyMap<string, OwnershipSubject>) {
    const subjects = snapshot ?? live;
    function mapping(id: string) {
      const subject = subjects.get(id);
      return [subject?.subjectKind, subject?.resources.sessionId];
    }
    let complete = true, prefix: string | undefined, generation: number | undefined;
    let auditStart = 0, eventStart = 0, handoffStart = 0;
    const { audits = [], events = [], handoffs = [] } = transaction;
    if (snapshot && activity.restoreProjection && activity.saveProjection) {
      const saved = await activity.restoreProjection();
      generation = saved.generation;
      let prior: z.infer<typeof watermark> | undefined;
      try { if (saved.prefix) prior = watermark.parse(JSON.parse(saved.prefix)); } catch { /* reconcile from keys */ }
      const audit = verify(audits, prior?.audits, a => [a.auditId, a.subjectId, a.operation, a.actor,
        a.occurredAt, mapping(a.subjectId), subjects.get(a.subjectId)?.budget?.declaration.allocation.unit]);
      const event = verify(events, prior?.events, e => [e.eventId, e.workerId, e.submissionHash, e.timestamp,
        e.controllerLeaseVersion, e.state, e.resolvedAt, e.resolvedBy, mapping(e.workerId)]);
      const handoff = verify(handoffs, prior?.handoffs, h => [h.handoffId, h.issuedBy, h.recipient, h.issuedAt,
        h.state, h.acknowledgedAt, h.consumedAt, h.manifest.map(w => [w.workerId, mapping(w.workerId)])]);
      auditStart = audit.skip; eventStart = event.skip; handoffStart = handoff.skip;
      prefix = JSON.stringify({ version: 2, audits: audit.next, events: event.next, handoffs: handoff.next });
    }
    const emit = async (workerId: string, key: string, fields: Pick<ActivityInput, "kind" | "provenance" | "operation" | "occurredAt" | "coordination"> & Partial<ActivityInput>) => {
      const subject = subjects.get(workerId);
      if (subject?.subjectKind === "orchestrator") return true;
      const sessionId = subject?.resources.sessionId;
      try {
        if (!sessionId) {
          if (activity.noteGap) await activity.noteGap(key);
          else complete = false;
          return true;
        }
        const input: ActivityInput = { schemaVersion: 1, eventId: eventId(key), sourceKey: key,
          runId: workerId, workerId, sessionId, observedAt: new Date().toISOString(),
          coverage: "complete-for-source", outcome: "observed", ...fields,
        };
        if (activity.capture) await activity.capture(input, true);
        else await activity.append(input);
        return true;
      } catch {
        // Continue independent items, but never checkpoint over a failed capture.
        complete = false;
        return false;
      }
    };
    for (let i = auditStart; i < audits.length; i++) {
      const audit = audits[i]!;
      // Old brokers audited every clock tick. Keep those audits in the authority log, but
      // do not repopulate the expiring activity feed with them on every recovery.
      if (audit.operation === "budget-observe"
        && subjects.get(audit.subjectId)?.budget?.declaration.allocation.unit === "wall-clock-ms") continue;
      const key = `coordination:audit:${audit.auditId}`;
      await emit(audit.subjectId, key, { kind: audit.operation === "lifecycle" ? "worker.lifecycle" : "worker.control",
        operation: audit.operation === "lifecycle" ? "lifecycle" : "control", provenance: "broker", occurredAt: audit.occurredAt,
        payloadRef: `orchestration/worker-coordination-v1.jsonl#audit=${audit.auditId}`,
        coordination: { auditId: audit.auditId, actor: audit.actor, operation: audit.operation },
      });
    }
    for (let i = eventStart; i < events.length; i++) {
      const report = events[i]!;
      const key = `coordination:report:${report.workerId}:${digest(report.eventId)}:received`;
      const received = await emit(report.workerId, key, { kind: "worker.report", operation: "control", provenance: "worker-report",
        causationId: eventId(key),
        occurredAt: report.timestamp, sourceHash: report.submissionHash,
        payloadRef: `orchestration/worker-coordination-v1.jsonl#report=${encodeURIComponent(report.eventId)}`,
        coordination: { reportId: report.eventId, leaseVersion: report.controllerLeaseVersion, state: "received" },
      });
      if (received && report.state !== "active") await emit(report.workerId, `${key}:${report.state}`, {
        kind: "worker.control", operation: "control", provenance: "broker", parentEventId: eventId(key),
        causationId: eventId(key),
        ...(report.resolvedAt ? { occurredAt: report.resolvedAt } : {}),
        coordination: { reportId: report.eventId, state: report.state, ...(report.resolvedBy ? { actor: report.resolvedBy } : {}) },
      });
    }
    for (let i = handoffStart; i < handoffs.length; i++) {
      const handoff = handoffs[i]!;
      for (const worker of handoff.manifest) {
        const key = `coordination:handoff:${handoff.handoffId}:${worker.workerId}:pending`;
        const pending = await emit(worker.workerId, key, { kind: "worker.handoff", operation: "control", provenance: "broker", occurredAt: handoff.issuedAt,
          causationId: handoff.handoffId,
          payloadRef: `orchestration/worker-coordination-v1.jsonl#handoff=${handoff.handoffId}`,
          coordination: { handoffId: handoff.handoffId, state: "pending", actor: handoff.issuedBy, recipient: handoff.recipient },
        });
        if (pending && handoff.state !== "pending") await emit(worker.workerId, `${key}:${handoff.state}`, {
          kind: "worker.handoff", operation: "control", provenance: "broker", parentEventId: eventId(key),
          causationId: handoff.handoffId,
          ...(handoff.acknowledgedAt ?? handoff.consumedAt ? { occurredAt: handoff.acknowledgedAt ?? handoff.consumedAt } : {}),
          coordination: { handoffId: handoff.handoffId, state: handoff.state, recipient: handoff.recipient },
        });
      }
    }
    if (complete && prefix && generation !== undefined && activity.saveProjection) {
      return activity.saveProjection(prefix, generation);
    }
    return true;
  }
  return {
    append: async (transaction) => {
      await store.append(transaction);
      for (const subject of transaction.subjects ?? []) live.set(subject.subjectId, subject);
      try { await project(transaction); } catch { await activity.noteGap?.().catch(() => undefined); }
    },
    load: async () => {
      const state = await store.load();
      live.clear();
      for (const subject of state.subjects) live.set(subject.subjectId, subject);
      // Keep session mapping fixed across proof verification, capture and any recovery retry.
      const snapshot = new Map(live);
      try {
        for (let attempt = 0; attempt < 3; attempt++) {
          if (await project(state, snapshot)) return state;
        }
        throw new Error("ACTIVITY_PROJECTION_UNSTABLE");
      } catch { await activity.noteGap?.().catch(() => undefined); }
      return state;
    },
  };
}
