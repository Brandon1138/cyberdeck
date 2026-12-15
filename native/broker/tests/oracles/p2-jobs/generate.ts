// From repo root, node --import tsx native/broker/tests/oracles/p2-jobs/generate.ts
// Only temporary state. No broker, socket, providers or git.
import { rename, symlink, mkdtemp, mkdir, writeFile, readFile, readdir, stat, rm, realpath } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { mock } from "node:test";
import crypto from "node:crypto";
import { syncBuiltinESMExports } from "node:module";
import { z } from "zod";
import { agentMethods } from "../../../../../src/broker/server/agent-methods.js";
import { jobMethods } from "../../../../../src/broker/server/job-methods.js";
import { WorkflowService } from "../../../../../src/orchestration/workflow-service.js";
import { WorkflowStore } from "../../../../../src/persistence/workflow-store.js";
import { OrchestratorStore } from "../../../../../src/persistence/orchestrator-store.js";
import { SessionRecordSchema } from "../../../../../src/domain/session.js";
import { WorkflowRunSchema } from "../../../../../src/domain/workflow.js";
import { JobRecordSchema } from "../../../../../src/domain/job.js";
import { JobStore } from "../../../../../src/persistence/job-store.js";
import { LeaseStore } from "../../../../../src/persistence/lease-store.js";
import { ArtifactStore } from "../../../../../src/persistence/artifact-store.js";
import { Journal } from "../../../../../src/persistence/journal.js";
import { WorktreeLeaseManager } from "../../../../../src/control-plane/worktree-lease-manager.js";
import { AdmissionScheduler } from "../../../../../src/control-plane/admission-scheduler.js";
import { BudgetLedger } from "../../../../../src/control-plane/budget-ledger.js";
import { JobControlPlane } from "../../../../../src/control-plane/job-control-plane.js";
import { BrokerRuntimeConfigSchema } from "../../../../../src/config.js";
import { ControlPlaneReconciler } from "../../../../../src/control-plane/reconciler.js";
import { defaultProviderRegistry } from "../../../../../src/control-plane/provider-registry.js";

const now = () => "2026-12-15T00:00:00.123Z";
const id = (n: number) => "10000000-0000-4000-8000-" + String(n).padStart(12, "0");
const actor = id(1), other = id(2), jobId = id(3), correlationId = id(4);
const request = { provider: "codex", cwd: "/work", sandbox: "read-only", instruction: "observe" };
const config = { budget: { schemaVersion: 1, maxTotalTokens: 10 }, concurrency: { schemaVersion: 1, maxConcurrentJobs: 1 } };
let serial = 100;
const sources = { now, idFactory: () => id(serial++) };
async function tree(root: string) {
  const files = [];
  for (const path of (await readdir(root, { recursive: true })).sort()) {
    const info = await stat(join(root, path));
    files.push({ path, mode: info.mode & 0o7777, ...(info.isFile() ? { body: await readFile(join(root, path), "utf8") } : {}) });
  }
  return files;
}
type Run = (method: string, params: unknown, apply?: () => Promise<unknown>) => Promise<void>;
async function fixture(name: string, prepare: (root: string) => Promise<void>, exercise: (root: string, run: Run) => Promise<void>) {
  const root = await realpath(await mkdtemp(join(tmpdir(), "p2-jobs-")));
  const calls: unknown[] = [];
  try {
    await prepare(root);
    const before = await tree(root);
    serial = 100;
    const declarations = name === "versions" ? BrokerRuntimeConfigSchema.parse(versions) : config;
    const scheduler = new AdmissionScheduler({ limits: declarations.concurrency, ...sources });
    const budgets = new BudgetLedger({ declaration: declarations.budget, now });
    const newPlane = () => new JobControlPlane({ registry: defaultProviderRegistry(), journal: new Journal(root),
      store: new JobStore(root, sources), scheduler, budgets, ...sources });
    let controlPlane = newPlane();
    let cancellation: unknown;
    if (name === "measured" || name === "cancellation" || name === "rejected") {
      controlPlane.registerAdapter({
        provider: "codex",
        dispatch: async ({ jobId }) => ({ schemaVersion: 1, jobId, acceptedAt: now() }),
        cancel: async ({ jobId }) => (cancellation ?? { accepted: true, jobId }) as never,
        onReport: () => () => {},
      });
    }
    await controlPlane.recover();
    if (name !== "quarantine") scheduler.openAdmission();
    const workflows = new WorkflowService({ get: session }, new OrchestratorStore(root), new WorkflowStore(root),
      { enqueue: async () => { throw Error("unexpected wake"); } });
    const handlers = { ...agentMethods, ...jobMethods };
    const server = { options: { workflows, controlPlane } };
    const run: Run = async (method, params, apply) => {
      try {
        if (method === "restart") {
          controlPlane = newPlane();
          await controlPlane.recover();
          server.options.controlPlane = controlPlane;
          apply = async () => controlPlane.listJobs();
        }
        if (method === "adapter.cancel") {
          cancellation = params;
          apply = () => controlPlane.cancel(id(100));
        }
        if (method === "reconcile") {
          if (name === "quarantine") scheduler.openAdmission();
          const reconciler = new ControlPlaneReconciler({ controlPlane, now, artifacts: new ArtifactStore(root),
            leases: new WorktreeLeaseManager({ store: new LeaseStore(root, sources), ...sources }) });
          apply = () => reconciler.reconcile();
        }
        const result = await (apply ? apply() : handlers[method]!(server as never, {} as never, { type: "request", id: 1, method, params }));
        calls.push({ method, params, result });
      } catch (e) {
        const code = e instanceof z.ZodError ? "INVALID_REQUEST" : (e as NodeJS.ErrnoException).code;
        if (!code) throw e;
        calls.push({ method, params, error: { code, message: (e as Error).message } });
      }
    };
    await exercise(root, run);
    const after = await tree(root);
    const lines = ["{", '"before":' + JSON.stringify(before) + ',', '"calls":[',
      calls.map(c => JSON.stringify(c)).join(",\n"), '],', '"after":' + JSON.stringify(after), '}', ''];
    await writeFile(new URL(name + ".json", import.meta.url), lines.join("\n").replaceAll(root, "$STATE"));
  } finally { await rm(root, { recursive: true, force: true }); }
}
function session(sessionId: string) {
  if (![actor, other, id(8)].includes(sessionId)) throw Object.assign(Error("Session " + sessionId + " was not found"), { code: "SESSION_NOT_FOUND" });
  return SessionRecordSchema.parse({ provider: "codex", cwd: sessionId === id(8) ? "/outside" : "/work", detached: true,
    sandbox: "read-only", id: sessionId, createdAt: now(), updatedAt: now(), executionState: "exited", attachmentState: "detached",
    pid: 0, exitCode: 0, childIds: [], pinned: true });
}
const create = { actorSessionId: actor, name: " \ufeff demo \ud800 🦀 ", participantSessionIds: [other, actor, other], limits: { maxHops: 0 } };
const noSeed = async () => {};
async function workflowSeed(root: string) {
  const scope = { kind: "workspace" as const, cwd: "/work" };
  await new OrchestratorStore(root).put({ key: "workspace:/work", kind: "primary", sessionId: actor, provider: "codex", cwd: "/work",
    sandbox: "read-only", scope, grant: { subjectSessionId: actor, capabilities: ["workflow.run"], scope }, createdAt: now(), updatedAt: now() });
  await mkdir(join(root, "sessions"), { mode: 0o700 });
  const catalog = [actor, other, id(8)].map((s, i) => JSON.stringify({ eventId: id(10 + i), persistedAt: now(), recordType: "session.snapshot", record: session(s) }) + "\n").join("");
  await writeFile(join(root, "sessions/catalog.jsonl"), catalog, { mode: 0o600 });
  await new WorkflowStore(root).putRun(WorkflowRunSchema.parse({ id: id(9), ownerSessionId: actor, name: "done", participantSessionIds: [actor],
    limits: {}, status: "completed", messageCount: 0, turnCount: 0, createdAt: now(), updatedAt: now() }));
}
await fixture("workflows", workflowSeed, async (_, run) => {
  mock.timers.enable({ apis: ["Date"], now: Date.parse(now()) });
  mock.method(crypto, "randomUUID", sources.idFactory);
  syncBuiltinESMExports();
  try {
    await run("agent.workflow.create", create);
    await run("agent.workflow.cancel", { actorSessionId: actor, runId: id(100) });
    await run("agent.workflow.cancel", { actorSessionId: other, runId: id(9) });
    await run("workflow.cancel", { runId: id(9), reason: "closed\nby operator" });
    await run("workflow.cancel", { runId: id(9) });
    await run("workflow.cancel", { runId: id(7) });
    await run("agent.workflow.create", { ...create, actorSessionId: other });
    await run("agent.workflow.create", { ...create, participantSessionIds: [id(8)] });
    await run("agent.workflow.create", { ...create, participantSessionIds: [id(77)] });
  } finally { mock.reset(); syncBuiltinESMExports(); }
});

const artifact = { id: id(6), name: "note", mediaType: "text/plain", byteLength: 3,
  content: { kind: "inline", text: "abc", mediaType: "text/plain" }, createdAt: now() };
const report = { jobId, correlationId, reportedAt: now(), result: { outcome: "completed", summary: "ok\ud800", artifacts: [artifact] },
  usage: { costUsd: 1e-7, inputTokens: 4, outputTokens: 6 } };
async function seed(root: string) {
  const record = JobRecordSchema.parse({ id: jobId, request, correlationId, lifecycle: { status: "running", startedAt: now() },
    parentJobId: id(5), createdAt: now(), updatedAt: now() });
  await new JobStore(root, { now, idFactory: () => id(90) }).append({ record, idempotencyKey: "stable-key", parentSessionId: actor });
}
await fixture("jobs", seed, async (_, run) => {
  await run("job.acknowledgeReport", { jobId });
  await run("job.report", { report: { ...report, jobId: id(77) } });
  await run("job.report", { report: { ...report, result: { outcome: "failed", error: { code: "RUNTIME_INTERRUPTED", message: "lost" }, artifacts: [] } } });
  await run("job.report", { report });
  await run("job.report", { report });
  await run("job.acknowledgeReport", { jobId });
  await run("job.acknowledgeReport", { jobId });
});
await fixture("validation", noSeed, async (_, run) => {
  await run("agent.workflow.create", { actorSessionId: "bad", name: " ", participantSessionIds: [], limits: { maxMessages: 0, maxTurns: 201, maxHops: 1.5 } });
  await run("agent.workflow.create", { ...create, participantSessionIds: "" });
  await run("agent.workflow.create", { ...create, name: [] });
  await run("agent.workflow.create", { ...create, name: { length: 0 }, participantSessionIds: { length: "2" } });
  await run("job.report", { report: { ...report, result: { outcome: "completed", artifacts: [
    { ...artifact, name: [], mediaType: [], content: { ...artifact.content, mediaType: [] } }
  ] } } });
  await run("agent.workflow.cancel", {});
  await run("workflow.cancel", { runId: actor, reason: null });
  await run("job.acknowledgeReport", { jobId: "x" });
  await run("job.report", { report: { ...report, reportedAt: "2026-02-29T00:00:00Z", result: { outcome: "n/a" }, usage: { totalTokens: -1 } } });
  await run("job.report", { report: { ...report, result: { outcome: "completed", artifacts: [{ ...artifact, content: { kind: "file", path: "relative" } }] } } });
});
await fixture("replay", seed, async (_, run) => {
  await run("job.submit", { request, idempotencyKey: "stable-key", correlationId });
  await run("job.report", { report: { ...report, usage: { schemaVersion: 2 } } });
  await run("job.report", { report });
  await run("job.get", { jobId });
  await run("job.acknowledgeReport", { jobId });
  await run("job.acknowledgeReport", { jobId });
  await run("restart", {});
  await run("job.acknowledgeReport", { jobId });
});
await fixture("admission", noSeed, async (_, run) => {
  await run("job.submit", { request, idempotencyKey: "key", correlationId });
  await run("job.submit", { request, idempotencyKey: "key", correlationId });
  await run("control.budget", {});
});
await fixture("measured", noSeed, async (_, run) => {
  const parentJobId = id(100);
  await run("job.submit", { request, idempotencyKey: "parent", correlationId });
  await run("job.delegate", { request, parentJobId, delegationId: id(80), correlationId });
  await run("control.queue", {});
  await run("job.report", { report: { ...report, jobId: parentJobId } });
  await run("job.report", { report: { ...report, jobId: parentJobId } });
  await run("control.queue", {});
  await run("control.budget", {});
  await run("job.delegate", { request, parentJobId, delegationId: id(81), correlationId });
});
await fixture("artifacts", noSeed, async (root, run) => {
  const store = new ArtifactStore(root, sources);
  const meta = { name: "π", mediaType: "text/plain", logicalKind: "report", producedByJobId: jobId };
  const content = "alpha\n🦀\0";
  for (const name of ["π", "duplicate"]) await run("put", { ...meta, name, content }, () => store.write({ ...meta, name, content }));
  await run("put", { ...meta, content, name: "../x" }, () => store.write({ ...meta, content, name: "../x" }));
  await run("put", { ...meta, content, logicalKind: "" }, () => store.write({ ...meta, content, logicalKind: "" }));
  await run("get", "bad", () => store.read("bad"));
  await run("get", id(50), () => store.read(id(50)));
  const read = async () => {
    const value = await store.read(id(100));
    return { ...value, content: value.content.toString() };
  };
  await run("get", id(100), read);
  await run("corrupt", id(100), async () => {
    const stored = await store.read(id(100));
    if (stored.descriptor.content.kind !== "file") throw Error("expected file");
    await writeFile(stored.descriptor.content.path, "Alpha\n🦀\0");
    return read();
  });
});
await fixture("leases", noSeed, async (root, run) => {
  const store = new LeaseStore(root, sources);
  let manager = new WorktreeLeaseManager({ store, ...sources });
  const p = { repositoryPath: root, worktreePath: root, access: "workspace-write" as const, holderJobId: jobId };
  await run("acquire", p, () => manager.acquire(p));
  await run("conflict", p, () => manager.acquire(p));
  const grant = manager.findByJob(jobId)[0]!;
  await run("renew", grant, () => manager.renew(grant));
  manager = new WorktreeLeaseManager({ store, ...sources });
  await run("recover", {}, () => manager.recover());
  await run("conflict", p, () => manager.acquire(p));
  await run("resolve", grant, () => manager.resolveOrphan(grant, { operatorConfirmed: true }));
  await run("acquire", p, () => manager.acquire(p));
});

await fixture("rejected", noSeed, async (_, run) => {
  const invalid = { request: { ...request, schemaVersion: 2 }, idempotencyKey: "bad", correlationId };
  await run("job.submit", invalid);
  await run("job.submit", { ...invalid, request });
  await run("job.submit", { request, idempotencyKey: "good", correlationId });
  await run("control.queue", {});
  await run("job.report", { report: { ...report, jobId: id(101), usage: { schemaVersion: 2 } } });
  await run("control.queue", {});
  await run("control.budget", {});
});
await fixture("cancellation", noSeed, async (_, run) => {
  const jobId = id(100);
  await run("job.submit", { request, idempotencyKey: "key", correlationId });
  for (const reply of [{ accepted: true }, { accepted: false, jobId }, { accepted: false, jobId, code: "bad" },
    { accepted: true, jobId: "bad" }, {}, { extra: 1, code: "CANCELLATION_NOT_SUPPORTED", jobId, accepted: false }]) {
    await run("adapter.cancel", reply);
    await run("control.queue", {});
    await run("control.budget", {});
  }
  await run("adapter.cancel", { extra: 1, jobId, accepted: true });
  await run("control.queue", {});
});
const versions = { budget: { maxJobs: 3, schemaVersion: 2 }, concurrency: { maxConcurrentJobs: 2, schemaVersion: 3 } };
await fixture("versions", async root => writeFile(join(root, "config.json"), JSON.stringify(versions), { mode: 0o600 }), async (_, run) => {
  await run("control.budget", {});
  await run("control.queue", {});
  await run("job.report", { report });
  await run("control.budget", {});
  await run("control.queue", {});
});
await fixture("workflow_io", async root => {
  await workflowSeed(root);
  const path = join(root, "orchestration/workflow-runs.jsonl");
  await rm(path);
  await mkdir(path, { mode: 0o700 });
}, async (_, run) => {
  await run("workflow.cancel", { runId: actor });
  await run("workflow.list", {});
  await run("agent.workflow.create", create);
});
await fixture("alias", seed, async (root, run) => {
  const artifacts = new ArtifactStore(root, sources);
  const meta = { name: "alias", mediaType: "text/plain", logicalKind: "report", content: "confined" };
  await run("put", meta, () => artifacts.write(meta));
  const path = join(root, "artifacts/sha256");
  await rename(path, join(root, "blobs"));
  await symlink("../blobs", path);
  try {
    await run("reconcile", {});
    await run("get", id(101), async () => {
      const value = await artifacts.read(id(101));
      return { ...value, content: value.content.toString() };
    });
  } finally {
    await rm(path);
    await rename(join(root, "blobs"), path);
  }
});

// Quarantine releases the first queued job's slot and pumps the second job.
// Reconciliation must still report both original queued statuses, in order.
await fixture("quarantine", noSeed, async (_, run) => {
  for (const idempotencyKey of ["first", "second"]) await run("job.submit", { request, idempotencyKey, correlationId });
  await run("reconcile", {});
  await run("job.list", {});
});
