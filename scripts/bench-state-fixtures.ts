import { mkdir, open } from "node:fs/promises";
import { dirname } from "node:path";
import { InstructionRecordSchema } from "../src/domain/instruction.js";
import { OrchestratorBindingSchema, ORCHESTRATOR_GRANT_CAPABILITIES, orchestratorController, STRIGOI_KEY } from "../src/domain/orchestrator.js";
import { SessionRecordSchema } from "../src/domain/session.js";
import { WORKER_COORDINATION_SCHEMA_VERSION as schemaVersion } from "../src/domain/worker-coordination.js";
import type { CoordinationTransaction } from "../src/domain/worker-coordination-state.js";
import { InstructionStore } from "../src/persistence/instruction-store.js";
import { OrchestratorStore } from "../src/persistence/orchestrator-store.js";
import { SessionStore } from "../src/persistence/session-store.js";
import { WorkerCoordinationStore } from "../src/persistence/worker-coordination-store.js";

export interface Shape {
  threads: number;
  snapshots: number;
  coordinationMiB: number;
  instructions: number;
  bindings: number;
}

export const at = "2026-12-12T00:00:00.000Z";
export const id = (n: number, group = 0) =>
  `00000000-0000-4000-8${group.toString(16).padStart(3, "0")}-${n.toString(16).padStart(12, "0")}`;
const cwd = "/fixture/project";
const common = { provider: "codex", cwd, sandbox: "read-only", createdAt: at, updatedAt: at };
const scope = { kind: "fleet" };
function binding(resident: boolean) {
  const sessionId = id(resident ? 1 : 0);
  return OrchestratorBindingSchema.parse({
    ...common, sessionId, scope,
    grant: { subjectSessionId: sessionId, capabilities: ORCHESTRATOR_GRANT_CAPABILITIES, scope },
    ...(resident ? { key: STRIGOI_KEY, kind: "resident", resident: { name: "strigoi", incarnation: 1 } }
      : { key: "fleet", kind: "primary" }),
  });
}
export const resident = binding(true);
const primary = binding(false);
const actor = orchestratorController(primary);

export function instruction(i: number, workers: number) {
  return InstructionRecordSchema.parse({
    id: id(i, 1), messageId: id(i, 2), actorSessionId: id(0), targetSessionId: id(2 + i % workers),
    message: "Synthetic checkpoint ".repeat(24).trim(), status: "completed", hop: 0, createdAt: at, updatedAt: at,
  });
}

// Rotate through workers. One report per eight renewals, distributed over all workers.
export function renewal(i: number, workers: number, report?: { ordinal: number; sequence: number }): CoordinationTransaction {
  const index = i % workers;
  const subjectId = id(index + 2);
  const stamp = new Date(Date.parse(at) + i * 10).toISOString();
  const expiresAt = new Date(Date.parse(stamp) + 60_000).toISOString();
  return {
    subjects: [{
      schemaVersion, subjectId, subjectKind: "worker", lifecycle: "working", updatedAt: stamp,
      origin: { creatorControllerId: actor.controllerId, creatorSessionId: id(0), taskId: subjectId, threadId: subjectId, createdAt: at },
      resources: { sessionId: subjectId, eventStreamId: `worker:${subjectId}` },
      lease: { leaseId: id(index, 3), version: 1, state: "active", controller: actor,
        issuedAt: at, renewedAt: stamp, expiresAt, tokenHash: "a".repeat(64) },
      decisionGate: { state: "none" },
    }],
    audits: [{ auditId: id(i, 4), mutationId: `renew-${i}`, operation: i < workers ? "register" : "renew",
      subjectId, actor, occurredAt: stamp, newController: actor, newLeaseState: "active", reason: "fixture", outcome: "ok" }],
    events: report ? [{
      schemaVersion, eventId: id(i, 5), ...report,
      workerId: subjectId, taskId: subjectId, controllerLeaseVersion: 1, kind: "PROGRESS", severity: "info",
      interventionRequired: false, summary: "Synthetic progress ".repeat(30), continuation: "continuing",
      evidenceRefs: [], changedAssumptions: [], timestamp: stamp, receivedAt: stamp,
      submissionHash: "b".repeat(64), state: "closed",
    }] : [],
  };
}

async function writeRows(path: string, next: (i: number, bytes: number) => unknown) {
  await mkdir(dirname(path), { recursive: true, mode: 0o700 });
  const file = await open(path, "wx", 0o600);
  let bytes = 0, rows = 0, batch = "";
  try {
    for (;;) {
      const row = next(rows, bytes);
      if (row === undefined) break;
      const line = JSON.stringify(row) + "\n";
      batch += line;
      bytes += Buffer.byteLength(line);
      rows++;
      if (batch.length >= 1024 ** 2) { await file.writeFile(batch); batch = ""; }
    }
    if (batch) await file.writeFile(batch);
    await file.sync();
    return { rows, bytes };
  } finally { await file.close(); }
}

export async function generate(root: string, shape: Shape) {
  const workers = shape.threads - 2;
  const records = Array.from({ length: shape.threads }, (_, i) => SessionRecordSchema.parse({
    ...common, id: id(i), generation: 1, name: `Synthetic thread ${i}`, kind: i < 2 ? "orchestrator" : "worker",
    executionState: "exited", detached: true, attachmentState: "detached", attentionState: "done",
    pid: 0, exitCode: 0, childIds: [], pinned: true, latestPreview: "Synthetic response",
    providerInstructions: "x".repeat(20 * 1024),
    launchRecord: { mode: "launch", resolvedAt: at, executable: "/fixture/agent", cwd,
      args: ["y".repeat(3200)], cyberdeckEnv: {}, inheritedEnvCount: 0, truncated: false },
  }));
  const catalog = await writeRows(new SessionStore(root).path, i => i < shape.snapshots ? {
    recordType: "session.snapshot", eventId: id(i, 6), persistedAt: at, record: records[i] ?? records[2],
  } : undefined);
  const bindings = await writeRows(new OrchestratorStore(root).path, i => i < shape.bindings ? primary : undefined);
  const instructions = await writeRows(new InstructionStore(root).path,
    i => i < shape.instructions ? instruction(i, workers) : undefined);
  let events = 0;
  const sequences = new Map<number, number>();
  const coordination = await writeRows(new WorkerCoordinationStore(root).path, (i, bytes) => {
    if (i >= workers && bytes >= shape.coordinationMiB * 1024 ** 2) return undefined;
    const worker = i % workers;
    const sequence = (sequences.get(worker) ?? 0) + 1;
    const report = worker % 8 === Math.floor(i / workers) % 8 ? { ordinal: ++events, sequence } : undefined;
    if (report) sequences.set(worker, sequence);
    return { schemaVersion, recordType: "worker-coordination.transaction", transactionId: id(i, 7),
      persistedAt: new Date(Date.parse(at) + i * 10).toISOString(), checkpoints: [], liveness: [], receipts: [], handoffs: [], ...renewal(i, workers, report) };
  });
  return { catalog, bindings, instructions, coordination: { ...coordination, events } };
}
export type Fixture = Awaited<ReturnType<typeof generate>>;
