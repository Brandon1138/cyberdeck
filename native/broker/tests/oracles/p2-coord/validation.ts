// Regenerate with node --import tsx native/broker/tests/oracles/p2-coord/validation.ts.
// The server passes ZodError.message through unchanged, including issue and key order.
import assert from "node:assert/strict";
import { writeFile } from "node:fs/promises";
import { WorkerEventSubmitParamsSchema } from "../../../../../src/broker/worker-event-channel.js";
import {
  AgentLeaseParamsSchema, AgentWorkerEventsParamsSchema,
} from "../../../../../src/orchestration/worker-control-service.js";
import { WorkerHandoffParamsSchema } from "../../../../../src/orchestration/worker-handoff-service.js";

const schemas = {
  "agent.lease.control": AgentLeaseParamsSchema,
  "fleet.workerHandoff": WorkerHandoffParamsSchema,
  "worker.event.submit": WorkerEventSubmitParamsSchema,
  "agent.worker.events": AgentWorkerEventsParamsSchema,
};

const id = "11111111-1111-4111-8111-111111111111";
const invalidVersion = "22222222-2222-9222-8222-222222222222";
const blank = " \ufeff\t\u00a0\n";
const lease = { actorSessionId: id, action: "transfer", scope: "worker", reason: "move" };
const handoff = { recipientSessionId: id, workerIds: [id], directive: "go" };
const event = { workerId: id, kind: "PROGRESS", summary: "working" };
const poll = { actorSessionId: id };

const cases: Record<keyof typeof schemas, unknown[]> = {
  "agent.lease.control": [
    null, {},
    { ...lease, reason: [], waveId: { length: 0 }, mutationId: { length: "201" } },
    lease,
    { ...lease, scope: "wave", reason: blank, preview: true },
    { ...lease, actorSessionId: invalidVersion, action: "release", preview: true },
    { ...lease, action: "illegal", preview: true },
    { ...lease, action: "adopt", scope: "wave", waveId: "", mutationId: "x".repeat(201) },
    // Zod counts code points, so this reason fits and only the missing worker raises an issue.
    { ...lease, action: "renew", reason: "  " + "🚀".repeat(251) + "  " },
    { ...lease, action: "renew", workerId: id, reason: "x".repeat(501) },
    { ...lease, action: "acquire", workerId: 7, preview: null },
  ],
  "fleet.workerHandoff": [
    { ...handoff, workerIds: { length: 99 }, directive: [], reason: null },
    { ...handoff, workerIds: [], directive: blank, reason: blank },
    { ...handoff, recipientSessionId: "bad", workerIds: [id, invalidVersion, null] },
    { ...handoff, workerIds: Array(65).fill(id) },
    { ...handoff, directive: "a".repeat(2049), mutationId: "" },
  ],
  "worker.event.submit": [
    { ...event, eventId: { length: "bad" }, summary: [], checkpointCorrelationId: { length: true } },
    { ...event, eventId: blank, summary: "", checkpointCorrelationId: "" },
    { ...event, kind: "error", severity: "low", interventionRequired: 1, continuation: "done" },
    { ...event, structuredFacts: [], evidenceRefs: ["ok", 1], changedAssumptions: null },
    { ...event, eventId: "x".repeat(257), recommendedAction: false },
  ],
  "agent.worker.events": [
    { ...poll, cursor: -0.5, limit: 1.2, waveId: [], acknowledgeHandoffIds: { length: "2" } },
    { ...poll, cursor: -1, limit: 51, acknowledgeHandoffIds: [] },
    { ...poll, cursor: 0.25, limit: 0, acknowledgeHandoffIds: [id, id] },
    { ...poll, cursor: Number.MAX_SAFE_INTEGER + 1, acknowledgeHandoffIds: ["bad"] },
    { ...poll, view: "pending", kinds: ["none"], severities: [] },
    { ...poll, acknowledgeHandoffIds: id, cursor: "0" },
  ],
};

const rows = Object.entries(cases).flatMap(([method, inputs]) => inputs.map((params) => {
  const result = schemas[method as keyof typeof schemas].safeParse(params);
  assert(!result.success, `case unexpectedly valid for ${method} ${JSON.stringify(params)}`);
  return JSON.stringify({ method, params, error: result.error.message });
}));
await writeFile(new URL("validation.json", import.meta.url), "[\n" + rows.join(",\n") + "\n]\n");

// MutationReceipt.result is z.unknown on initial replay. The coordination
// service parses the operation-specific result only on a matching retry.
const { z } = await import("zod");
const { OwnershipMutationResultSchema } = await import("../../../../../src/domain/worker-coordination.js");
const { WorkerHandoffSchema } = await import("../../../../../src/domain/worker-handoff.js");
await writeFile(new URL("../../../src/methods/leases/receipts.json", import.meta.url), JSON.stringify({
  ownership: z.toJSONSchema(OwnershipMutationResultSchema, { io: "input" }),
  handoff: z.toJSONSchema(WorkerHandoffSchema, { io: "input" }),
}) + "\n");
