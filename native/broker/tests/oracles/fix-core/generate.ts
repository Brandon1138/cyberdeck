// node --import tsx native/broker/tests/oracles/fix-core/generate.ts
// The server prototype supplies the error classifier. No server is constructed.
import { writeFile } from "node:fs/promises";
import { BrokerServer } from "../../../../../src/broker/server.js";
import type { SessionRecord } from "../../../../../src/domain/session.js";
import { WorkerExecutionPolicySchema, resolveWorkerExecution, ExecutionError } from "../../../../../src/domain/worker-execution.js";
import { WorkerStallTracker, waitReading } from "../../../../../src/orchestration/session/worker-turn-state.js";
import { CodexProviderAdapter } from "../../../../../src/providers/codex.js";
import { ContainerProviderAdapter } from "../../../../../src/runtime/execution/container-provider-adapter.js";
import { OrbStackExecutor } from "../../../../../src/runtime/execution/orbstack-executor.js";

async function failure(run: () => unknown) {
  try { await run(); } catch (error) {
    if (!(error instanceof Error)) throw error;
    return { code: BrokerServer.prototype["errorCode"](error), message: error.message };
  }
  throw Error("expected refusal");
}
const policy = WorkerExecutionPolicySchema.parse({ hostProfile: "Bad Profile" });
const record = {
  id: "11111111-1111-4111-8111-111111111111", kind: "worker", executor: "host", provider: "codex",
  cwd: "/source", sandbox: "read-only", providerInstructions: "synthetic instructions",
} as SessionRecord;
const host = new CodexProviderAdapter({ sourceEnvironment: {}, nativeSessionId: "22222222-2222-4222-8222-222222222222" });
const adapter = new ContainerProviderAdapter(host, "/unused");
const drafts = [false, true].map(resume => {
  const draft = { ...record };
  const plan = resume ? adapter.buildResumeSpec(draft) : adapter.buildLaunchSpec(draft, "hello");
  return { draft, args: plan.args };
});
const backend = new OrbStackExecutor({
  profile: { image: "sha256:" + "a".repeat(64), cpus: 1, memoryBytes: 268435456, slots: 1, network: "none" },
} as ConstructorParameters<typeof OrbStackExecutor>[0]);
const errors = {
  badProfile: await failure(() => resolveWorkerExecution({}, policy)),
  mismatch: await failure(() => resolveWorkerExecution({ executionProfile: "other" }, policy)),
  workspace: await failure(() => adapter.buildLaunchSpec({
    ...record, executor: "orbstack-container", workspace: { provisioning: "worker-provisioned", writableRoots: [] },
  } as unknown as SessionRecord)),
  network: await failure(() => backend.prepare({} as never)),
  unavailable: await failure(() => { throw new ExecutionError("EXECUTOR_UNAVAILABLE"); }),
};
const tracker = new WorkerStallTracker();
for (let i = 0; i < 70; i++) tracker.update(i, undefined, undefined, i * 1000);
const stall = {
  since: tracker.observation!.unchangedSinceMs,
  reading: waitReading({ state: "stalled", stalledForSeconds: 70 } as Parameters<typeof waitReading>[0], 122),
};
await writeFile(new URL("expected.json", import.meta.url), JSON.stringify({ drafts, errors, stall }, null, 2) + "\n");
