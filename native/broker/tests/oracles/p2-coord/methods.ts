// Regenerate from the repo root with node --import tsx native/broker/tests/oracles/p2-coord/methods.ts.
// The clock, UUIDs and tokens are deterministic inputs to the real services and store.
// journal.jsonl is their untouched output. Each step names the prefix that existed at return.
import assert from "node:assert/strict";
import { mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { WorkerCoordinationService } from "../../../../../src/broker/worker-coordination.js";
import { WorkerEventChannel } from "../../../../../src/broker/worker-event-channel.js";
import { BrokerWorkerLeaseCredentialCustodian } from "../../../../../src/broker/worker-lease-credential-custodian.js";
import {
  ORCHESTRATOR_GRANT_CAPABILITIES, OrchestratorBindingSchema, orchestratorController,
} from "../../../../../src/domain/orchestrator.js";
import { SessionRecordSchema } from "../../../../../src/domain/session.js";
import { WorkerControlService } from "../../../../../src/orchestration/worker-control-service.js";
import { WorkerHandoffService } from "../../../../../src/orchestration/worker-handoff-service.js";
import { migrateLegacyWorkerSessions } from "../../../../../src/persistence/migrations/0001-worker-coordination.js";
import { OrchestratorStore } from "../../../../../src/persistence/orchestrator-store.js";
import { WorkerCoordinationStore } from "../../../../../src/persistence/worker-coordination-store.js";

const now = "2026-12-15T00:00:00.000Z";
const primary = "11111111-1111-4111-8111-111111111111";
const peer = "22222222-2222-4222-8222-222222222222";
const workerId = "33333333-3333-4333-8333-333333333333";
const manual = "44444444-4444-4444-8444-444444444444";
const managed = "55555555-5555-4555-8555-555555555555";
const orphan = "66666666-6666-4666-8666-666666666666";
const unknownParent = "77777777-7777-4777-8777-777777777777";
const reporting = "88888888-8888-4888-8888-888888888888";
const cwd = "/fixture/repo";

const sessions = [
  { id: primary, kind: "orchestrator", name: "Primary" },
  { id: peer, kind: "orchestrator", name: "Peer" },
  { id: workerId, kind: "worker", name: "Adopted" },
  { id: manual, kind: "worker", name: "Manual", attentionState: "needs-input" },
  { id: managed, kind: "worker", name: "Bound", parentSessionId: primary },
  { id: orphan, kind: "worker", name: "Unresolved", parentSessionId: unknownParent },
  { id: reporting, kind: "worker", name: "First report" },
].map((record) => SessionRecordSchema.parse({
  provider: "codex", cwd, detached: true, sandbox: "workspace-write",
  createdAt: now, updatedAt: now, executionState: "active", attachmentState: "detached",
  attentionState: "working", pid: 123, exitCode: null, childIds: [], ...record,
}));
const bindings = [primary, peer].map((sessionId) => OrchestratorBindingSchema.parse({
  key: sessionId === primary ? "fleet" : `fleet:peer:${sessionId}`,
  kind: sessionId === primary ? "primary" : "peer",
  sessionId, provider: "codex", cwd, sandbox: "workspace-write", scope: { kind: "fleet" },
  grant: { subjectSessionId: sessionId, capabilities: ORCHESTRATOR_GRANT_CAPABILITIES, scope: { kind: "fleet" } },
  createdAt: now, updatedAt: now,
}));

async function generate(root: string) {
  let ids = 0;
  let tokens = 0;
  let at = now;
  const clock = () => at;
  const idFactory = () => `00000000-0000-4000-8000-${String(++ids).padStart(12, "0")}`;
  const tokenFactory = () => `oracle-token-${String(++tokens).padStart(32, "0")}`;
  const store = new WorkerCoordinationStore(root, { now: clock, idFactory });
  const coordination = new WorkerCoordinationService({ store, now: clock, idFactory, tokenFactory });
  await coordination.initialize();
  const records = new Map(sessions.map((s) => [s.id, { ...s }]));
  const registry = {
    get(id: string) {
      const session = records.get(id);
      assert(session, `missing test session ${id}`);
      return session;
    },
    onSessionUpdate: () => () => {},
    ownsProcess: () => true,
    isStopRequested: () => false,
    stopRequestedAt: () => undefined,
    stop: async () => assert.fail(),
    forceStop: () => assert.fail(),
    answerWorkerModal: async () => assert.fail(),
    workerTruth: () => assert.fail(),
  };
  const orchestrators = new OrchestratorStore(root);
  for (const binding of bindings) await orchestrators.put(binding);
  const bindingBytes = await readFile(orchestrators.path);
  const credentials = new BrokerWorkerLeaseCredentialCustodian();
  const options = { coordination, registry, orchestrators, credentials };
  const control = new WorkerControlService({ ...options, now: () => Date.parse(at) });
  const handoffs = new WorkerHandoffService(options);
  const channel = new WorkerEventChannel(
    coordination, registry, orchestrators, { enqueue: async () => assert.fail() }, clock, credentials,
  );
  const steps: object[] = [];
  let journal = Buffer.alloc(0);
  async function step<T>(
    method: string, params: object, operation: () => Promise<T>, added: number,
    rename?: { id: string; name: string },
  ) {
    if (rename) registry.get(rename.id).name = rename.name;
    const result = await operation();
    const bytes = await readFile(store.path);
    assert.deepEqual(bytes.subarray(0, journal.length), journal);
    assert.equal(bytes.subarray(journal.length).toString().split("\n").length - 1, added);
    assert.equal(bytes.at(-1), 10);
    if (!added) assert.deepEqual(bytes, journal);
    journal = bytes;
    const lines = bytes.toString().split("\n").length - 1;
    steps.push({ method, params, ...(at !== now && { at }), ...(rename && { rename }), result, lines });
    return result;
  }

  // Exercise absent and unresolved parents. Leave two workers unseen for handoff and reporting.
  const sessionIds = [primary, workerId, managed, orphan];
  const migrate = () => migrateLegacyWorkerSessions({
    sessions: sessionIds.map(registry.get), coordination,
    async resolveStableController(id) {
      const binding = await orchestrators.findBySessionId(id);
      return binding && orchestratorController(binding);
    },
  });
  assert.deepEqual(await step("migration", { sessionIds }, migrate, 3),
    { migrated: 3, orphaned: 2, alreadyMigrated: 0 });
  assert.deepEqual(await step("migration", { sessionIds }, migrate, 0),
    { migrated: 0, orphaned: 2, alreadyMigrated: 3 });

  const lease = (action: "adopt" | "release" | "acquire", actorSessionId: string, added: number) => {
    const params = { action, actorSessionId, scope: "worker" as const, workerId,
      reason: `  ${action} after review  `, mutationId: `fixture-${action}-${actorSessionId}` };
    return step("agent.lease.control", params, () => control.lease(params), added);
  };
  assert.equal((await lease("adopt", peer, 1)).summary.ACQUIRED, 1);
  assert.equal((await lease("adopt", peer, 0)).idempotentReplay, true);
  const report = {
    workerId, eventId: "  progress-1 ", kind: "PROGRESS" as const,
    summary: "First pass 🚀", structuredFacts: { ratio: 1e-7, tags: ["checked", "\ud800"] },
    evidenceRefs: ["test:1"], changedAssumptions: ["worker available"],
  };
  const submit = () => channel.submit(report);
  assert.equal((await step("worker.event.submit", report, submit, 1)).code, "accepted");
  assert.equal((await step("worker.event.submit", report, submit, 1)).code, "duplicate");
  assert.equal((await step("worker.event.submit", report, submit, 0)).code, "duplicate");
  assert.equal((await lease("release", peer, 1)).summary.RELEASED, 1);
  assert.equal((await lease("acquire", primary, 1)).summary.ACQUIRED, 1);

  const request = { recipientSessionId: peer, workerIds: [workerId, manual],
    directive: "  Finish both reviews.  ", mutationId: "directed" };
  const refusal = { ...request, workerIds: [...request.workerIds, workerId], mutationId: "duplicate" };
  const refused = await step("fleet.workerHandoff", refusal, () => handoffs.handoff(refusal), 0);
  assert.equal(refused.committed, false);
  assert.equal(coordination.getSubject(manual), undefined);
  const transfer = () => handoffs.handoff(request);
  const committed = await step("fleet.workerHandoff", request, transfer, 1);
  assert(committed.handoffId);
  assert.deepEqual(committed.transferred.map((t) => t.code), ["TRANSFERRED", "ACQUIRED"]);
  assert.deepEqual(await step("fleet.workerHandoff", request, transfer, 0,
    { id: manual, name: "Renamed after commit" }), committed);

  assert.equal((await lease("release", primary, 0)).summary.OWNERSHIP_LOST, 1);
  const followup = { ...request, workerIds: [manual], directive: "Then publish.", mutationId: "followup" };
  const second = await step("fleet.workerHandoff", followup, () => handoffs.handoff(followup), 1);
  assert(second.handoffId);
  assert.equal(second.transferred[0]?.code, "ALREADY_CONTROLLED");

  // Compare a transferred lease too. The registry has no runtime truth.
  const poll = { actorSessionId: peer, workerId: manual };
  const read = () => control.events(poll);
  const page = await step("agent.worker.events", poll, read, 0);
  assert.equal(page.state[0]?.leaseState, "active");
  assert.equal(page.state[0]?.leaseExpiresAt, "2026-12-15T00:00:30.000Z");
  assert.equal(page.handoffsHaveMore, true);
  assert.equal(page.handoffs?.length, 1);
  assert.equal(page.handoffs[0]?.handoffId, committed.handoffId);
  assert.deepEqual(await step("agent.worker.events", poll, read, 0), page);
  const ack = { ...poll, acknowledgeHandoffIds: [committed.handoffId] };
  const acknowledge = () => control.events(ack);
  const acknowledged = await step("agent.worker.events", ack, acknowledge, 1);
  assert.deepEqual(acknowledged.state, page.state);
  assert.equal(acknowledged.handoffs?.[0]?.handoffId, second.handoffId);
  assert.deepEqual(await step("agent.worker.events", ack, acknowledge, 0), acknowledged);
  const last = { ...poll, acknowledgeHandoffIds: [second.handoffId] };
  assert.equal((await step("agent.worker.events", last, () => control.events(last), 1)).handoffs, undefined);
  const auth = { scope: "worker" as const, actorSessionId: peer, workerId, reason: "continue review" };
  const renew = { ...auth, action: "renew" as const, mutationId: "renew" };
  assert.equal((await step("agent.lease.control", renew, () => control.lease(renew), 1)).summary.ALREADY_CONTROLLED, 1);
  assert.equal((await step("agent.lease.control", renew, () => control.lease(renew), 0)).idempotentReplay, true);
  const swap = { ...auth, action: "transfer" as const, mutationId: "swap", newControllerSessionId: primary };
  assert.equal((await step("agent.lease.control", swap, () => control.lease(swap), 1)).summary.TRANSFERRED, 1);
  const release = { ...auth, action: "release" as const, workerId: manual, mutationId: "release-manual" };
  assert.equal((await step("agent.lease.control", release, () => control.lease(release), 1)).summary.RELEASED, 1);

  // The batch combines an orphan (adopt) and a release (acquire) while skipping live subjects.
  const batch = { actorSessionId: peer, action: "adopt" as const, scope: "all-eligible" as const,
    mutationId: "batch", reason: "recover available workers" };
  const preview = { ...batch, preview: true };
  const plan = await step("agent.lease.control", preview, () => control.lease(preview), 0);
  assert.deepEqual(plan.summary, { eligible: 2, blocked: 2 });
  const result = await step("agent.lease.control", batch, () => control.lease(batch), 1);
  assert.equal(result.summary.ACQUIRED, 2);
  assert.deepEqual(result.plan, plan.plan);

  const update = { ...report, eventId: "progress-2", summary: "Review complete",
    structuredFacts: { ratio: 1, passed: true }, evidenceRefs: ["test:2"], changedAssumptions: [] };
  const merged = await step("worker.event.submit", update, () => channel.submit(update), 1);
  assert.deepEqual(merged.supersededEventIds, ["progress-1"]);
  const decision = { workerId: reporting, eventId: "bad-decision", kind: "DECISION_REQUEST" as const, summary: "Wait" };
  const rejected = await step("worker.event.submit", decision, () => channel.submit(decision), 0);
  assert.equal(rejected.errorCode, "INVALID_EVENT");
  assert.equal(coordination.getSubject(reporting), undefined);
  const first = { workerId: reporting, eventId: "risk-1", kind: "RISK" as const, summary: "No reviewer" };
  assert.equal((await step("worker.event.submit", first, () => channel.submit(first), 2)).code, "accepted");
  const checkpoint = { workerId, eventId: "checkpoint", kind: "CHECKPOINT" as const,
    checkpointCorrelationId: "unknown", summary: "Waiting" };
  const badCheckpoint = await step("worker.event.submit", checkpoint, () => channel.submit(checkpoint), 1);
  assert.equal(badCheckpoint.errorCode, "CHECKPOINT_CORRELATION_INVALID");

  const contest = { ...auth, action: "acquire" as const, mutationId: "contest" };
  const conflict = await step("agent.lease.control", contest, () => control.lease(contest), 1);
  assert.equal(conflict.results[0]?.code, "LEASE_CONFLICT");
  const recover = { ...contest, actorSessionId: primary, mutationId: "same-owner" };
  const recovered = await step("agent.lease.control", recover, () => control.lease(recover), 1);
  assert.equal(recovered.results[0]?.code, "ALREADY_CONTROLLED");

  // Give the primary a broker-managed lifetime. A disconnected peer has a
  // fixed grace period, while an external reporting token has its own TTL.
  for (const binding of bindings) {
    const controller = orchestratorController(binding);
    const sessionId = binding.sessionId;
    const state = sessionId === primary ? "connected" : "disconnected";
    await step("liveness", { sessionId, state }, async () => {
      await coordination.observeControllerLiveness({
        mutationId: `broker:orc-liveness:${sessionId}:1:${state}:${idFactory()}`,
        actor: controller, controller, state, session: { sessionId, generation: 1 },
        reason: state === "connected" ? "broker-managed orchestrator session alive"
          : "broker confirmed orchestrator session exit or absence",
      });
      return null;
    }, 1);
  }
  at = "2026-12-15T00:00:15.000Z";
  const expire = { mutationId: "expire-grace", reason: "peer absent after grace" };
  const expired = await step("expire", expire, () => coordination.expireLeases(expire), 1);
  assert.deepEqual(expired.outcomes.map((o) => o.subjectId), [orphan, manual]);
  assert.equal((await step("expire", expire, () => coordination.expireLeases(expire), 0)).idempotentReplay, true);
  at = "2026-12-15T00:00:30.000Z";
  const ttl = { mutationId: "expire-ttl", reason: "reporting heartbeat overdue" };
  const overdue = await step("expire", ttl, () => coordination.expireLeases(ttl), 1);
  assert.deepEqual(overdue.outcomes.map((o) => o.subjectId), [reporting]);

  const unicode = { ...request, recipientSessionId: primary, mutationId: "unicode",
    directive: "🙂".repeat(1025) + "\ud800" };
  const moved = await step("fleet.workerHandoff", unicode, () => handoffs.handoff(unicode), 1);
  assert(moved.committed && moved.handoffId);
  const longReport = { workerId, eventId: "unicode", kind: "RISK" as const, summary: "🙂".repeat(513) };
  assert.equal((await step("worker.event.submit", longReport, () => channel.submit(longReport), 1)).code, "accepted");
  const seen = { actorSessionId: primary, workerId: manual, acknowledgeHandoffIds: [moved.handoffId] };
  await step("agent.worker.events", seen, () => control.events(seen), 1);

  const reopened = new WorkerCoordinationService({ store, now: clock, idFactory, tokenFactory });
  await reopened.initialize();
  assert.equal(reopened.listHandoffs({ state: "pending" }).length, 0);

  const tree = [];
  for (const path of (await readdir(root, { recursive: true })).sort()) {
    const info = await stat(join(root, path));
    tree.push({ path, mode: info.mode & 0o777, ...(info.isFile() && { bytes: info.size }) });
  }
  assert.equal((await stat(`${store.path}.lock.sqlite`)).size, 0);
  assert.deepEqual(await readFile(orchestrators.path), bindingBytes);
  await writeFile(new URL("bindings.jsonl", import.meta.url), bindingBytes);
  await writeFile(new URL("journal.jsonl", import.meta.url), journal);
  const fixture = { now, sessions, bindings, steps, tree };
  const entries = Object.entries(fixture).map(([field, value]) => {
    const encoded = Array.isArray(value)
      ? "[\n" + value.map((v) => "    " + JSON.stringify(v)).join(",\n") + "\n  ]"
      : JSON.stringify(value);
    return `  "${field}": ${encoded}`;
  });
  await writeFile(new URL("cases.json", import.meta.url), "{\n" + entries.join(",\n") + "\n}\n");
}

const root = await mkdtemp(join(tmpdir(), "coord-oracle-"));
try {
  await generate(root);
} finally {
  await rm(root, { recursive: true, force: true });
}
