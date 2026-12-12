import { randomUUID } from "node:crypto";
import { effectiveInstruction, type InstructionRecord } from "../domain/instruction.js";
import type { SessionRecord } from "../domain/session.js";
import type { AgentActivityPort } from "./agent-activity-port.js";

import type { InstructionRepository } from "./session/session-ports.js";
/** Activity follows the acknowledged instruction write; recorder failure cannot rewrite its outcome. */
export function activityInstructionStore(store: InstructionRepository, recorder: AgentActivityPort,
  session: (id: string) => SessionRecord | undefined,
  capture?: (record: InstructionRecord, session: SessionRecord | undefined) => Promise<void>,
): InstructionRepository {
  return {
    ...(store.get && { get: store.get.bind(store) }),
    ...(store.listUnsettled && { listUnsettled: store.listUnsettled.bind(store) }),
    list: (id) => store.list(id),
    put: async (record) => {
      await store.put(record);
      const effective = effectiveInstruction(record);
      const worker = session(effective.targetSessionId);
      const kind = record.status === "completed" ? "instruction.settled" : `instruction.${record.status}` as const;
      await recorder.append({ schemaVersion: 1, eventId: record.status === "accepted" ? record.id : randomUUID(),
        ...(record.status === "accepted" ? {} : { parentEventId: record.id }), sourceKey: `instruction:${record.id}:${record.status}:${record.updatedAt}`,
        runId: record.workflowRunId ?? record.id, workerId: effective.targetSessionId, sessionId: effective.targetSessionId,
        instructionId: record.id, ...(worker?.generation === undefined ? {} : { generation: worker.generation }),
        ...(worker?.execution === undefined ? {} : { executionId: worker.execution.executionId }),
        ...(record.causationId === undefined ? {} : { causationId: record.causationId }),
        kind, operation: "instruction", provenance: "broker", coverage: worker === undefined ? "partial" : "complete-for-source",
        occurredAt: record.updatedAt, observedAt: new Date().toISOString(), outcome: "observed",
      }).catch(() => undefined);
      await capture?.(effective, worker).catch(() => undefined);
      if (record.status === "accepted" && (capture === undefined || worker?.executor !== "orbstack-container")) {
        await recorder.append({ schemaVersion: 1, eventId: randomUUID(), sourceKey: `native-capture-unwired:${record.id}`,
          runId: record.workflowRunId ?? record.id, workerId: effective.targetSessionId, sessionId: effective.targetSessionId,
          instructionId: record.id, observedAt: new Date().toISOString(), kind: "capture.gap", operation: "capture",
          provenance: "broker", coverage: "unavailable", outcome: "unknown", gap: "unsupported-source",
        }).catch(() => undefined);
      }
    },
  };
}
