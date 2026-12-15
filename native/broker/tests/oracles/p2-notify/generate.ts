// Run from the worktree root with node --import tsx. The only state is a new
// private directory. No broker, command-line client, provider or socket.
import crypto from "node:crypto";
import { syncBuiltinESMExports } from "node:module";
import { mock } from "node:test";
import { appendFile, lstat, mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { OrchestratorStore } from "../../../../../src/persistence/orchestrator-store.js";
import { OrchestratorNotificationStore } from "../../../../../src/persistence/orchestrator-notification-store.js";
import { OrchestratorAttentionStore } from "../../../../../src/persistence/orchestrator-attention-store.js";
import { OrchestratorNoticeFiles } from "../../../../../src/persistence/orchestrator-notice-files.js";
import { InstructionStore } from "../../../../../src/persistence/instruction-store.js";
import { ThreadTranscriptStore } from "../../../../../src/persistence/thread-transcript-store.js";
import { InstructionQueue } from "../../../../../src/orchestration/instruction-queue.js";
import { SessionUpdateBus } from "../../../../../src/orchestration/session/session-update-bus.js";
import { SessionWaitCoordinator } from "../../../../../src/orchestration/session/session-wait-coordinator.js";
import { OrchestratorNotificationControlPlane } from "../../../../../src/orchestration/orchestrator-notification-control.js";
import { OrchestratorAttentionControlPlane } from "../../../../../src/orchestration/orchestrator-attention-control.js";
import { OrchestratorControllerDirectory } from "../../../../../src/orchestration/orchestrator-controller-directory.js";
import { AgentControlService } from "../../../../../src/orchestration/agent-control-service.js";
import { OrchestratorAttentionScheduling } from "../../../../../src/broker/orchestrator-attention-scheduling.js";
import { OrchestratorNotificationDelivery } from "../../../../../src/broker/orchestrator-notification-delivery.js";
import { OrchestratorNotificationProducer } from "../../../../../src/broker/orchestrator-notification-producer.js";
import { agentMethods } from "../../../../../src/broker/server/agent-methods.js";
import { fleetMethods } from "../../../../../src/broker/server/fleet-methods.js";
import { projectWorkerTruth } from "../../../../../src/domain/worker-truth.js";
import { compactTerminalResult } from "../../../../../src/domain/terminal-replay.js";
import { SessionRecordSchema } from "../../../../../src/domain/session.js";
import { OrchestratorBindingSchema } from "../../../../../src/domain/orchestrator.js";
import { InstructionRecordSchema } from "../../../../../src/domain/instruction.js";

const stamp = "2026-12-15T00:00:00.000Z";
const id = (n: number) => `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
const actorSessionId = id(3), worker = id(1), cid = "orchestrator:fleet";
const root = await mkdtemp(join(tmpdir(), "notify-oracle-"));
const output = new URL("expected.json", import.meta.url);
type File = { mode: number; body?: string };
type Tree = Record<string, File>;
async function tree(name = "", result: Tree = {}): Promise<Tree> {
  for (const entry of (await readdir(join(root, name))).sort()) {
    const key = join(name, entry);
    const stat = await lstat(join(root, key));
    const file: File = { mode: stat.mode & 0o7777 };
    result[key] = file;
    if (stat.isDirectory()) await tree(key, result);
    else file.body = await readFile(join(root, key), "utf8");
  }
  return result;
}

let uuid = id(90);
let next = 200;
let ids: string[] = [];
const randomUUID = crypto.randomUUID;
const inboxId = () => { const key = id(++next); ids.push(key); return key; };
mock.timers.enable({ apis: ["Date"], now: Date.parse(stamp) });
crypto.randomUUID = (() => uuid) as typeof randomUUID;
syncBuiltinESMExports();
try {
  const bindings = new OrchestratorStore(root);
  const scope = { kind: "fleet" };
  const b = OrchestratorBindingSchema.parse({
    key: "fleet", sessionId: actorSessionId, provider: "codex", cwd: "/work", sandbox: "read-only", scope,
    grant: { subjectSessionId: actorSessionId, scope, capabilities: ["thread.read", "thread.enqueue"] },
    createdAt: stamp, updatedAt: stamp,
  });
  await bindings.put(b);
  const row = SessionRecordSchema.parse({
    latestPreview: "Tests passed\n› Explain this codebase",
    id: worker, name: "worker", provider: "cursor", cwd: "/work", sandbox: "read-only", detached: true,
    attachmentState: "detached", executionState: "exited", exitCode: 0, childIds: [], pid: 0,
    createdAt: stamp, updatedAt: stamp, pinned: true,
  });
  async function seed(name: string, value: unknown) {
    await writeFile(join(root, name), JSON.stringify(value) + "\n", { mode: 0o600 });
  }
  await mkdir(join(root, "sessions"), { mode: 0o700 });
  await seed("sessions/catalog.jsonl", { eventId: id(2), recordType: "session.snapshot", persistedAt: stamp, record: row });
  const base = await readFile(new URL("../../fixtures/store/ts/orchestration/worker-coordination-v1.jsonl", import.meta.url), "utf8");
  const source = JSON.parse(base.split("\n")[1]!);
  const subject = source.subjects[0];
  const event = { ...source.events[0], ordinal: 1, summary: "Input needed\nnow", severity: "critical",
    kind: "DECISION_REQUEST", interventionRequired: true, continuation: "awaiting-response" };
  await seed("orchestration/worker-coordination-v1.jsonl", {
    schemaVersion: 1, recordType: "worker-coordination.transaction", transactionId: id(8), persistedAt: stamp,
    subjects: [subject], events: [event],
  });
  const store = new InstructionStore(root);
  const message = {
    actorSessionId, targetSessionId: worker, message: "one", status: "rendered", createdAt: stamp, updatedAt: stamp,
    id: id(40), messageId: id(41), renderedAt: stamp, holdReason: "composer-occupied",
  };
  await store.put(InstructionRecordSchema.parse(message));
  await store.put(InstructionRecordSchema.parse({ ...message, id: id(42), messageId: id(43), status: "queued",
    targetSessionId: actorSessionId, renderedAt: undefined, holdDetail: "operator" }));
  const inbox = new OrchestratorNotificationStore(root, { now: () => stamp, idFactory: inboxId });
  await inbox.load();
  await inbox.append({ controllerId: cid, sessionId: worker, kind: "progress", summary: "first", severity: "info",
    wakeEligible: false, dedupeKey: "progress:original" });
  await inbox.append({ controllerId: cid, sessionId: worker, kind: "intervention", summary: "Second\r\nline",
    severity: "critical", wakeEligible: true, dedupeKey: "question" });
  await inbox.append({ controllerId: cid, sessionId: worker, kind: "settled", summary: "finished",
    severity: "info", wakeEligible: true, dedupeKey: `settled:${worker}:terminal` });
  await appendFile(inbox.path, '{"schemaVersion":1,"incomplete":"雪');
  await inbox.load();
  const controllers = new OrchestratorControllerDirectory(bindings);
  const bus = new SessionUpdateBus();
  const truth = (working: boolean) => projectWorkerTruth({
    executionState: working ? "active" : "exited", exitCode: working ? null : 0,
    activity: working ? "working" : "unknown", composer: { occupied: false, modalOpen: false },
    completedTurns: 0, canonicalTurns: 0, pendingInstructions: 0,
  });
  let working = false;
  const snapshot = () => ({ sessionId: worker, name: "worker", provider: "cursor", completedTurns: 0,
    text: compactTerminalResult(working ? "" : row.latestPreview!), truth: truth(working), status: working ? "working" : "exited" });
  const turns = { waitStatus: () => snapshot().status, waitResult: snapshot, deliverResult: (_: number, r: unknown) => r };
  const waits = new SessionWaitCoordinator({ bus, catalog: {
    requireRuntime: () => ({ turns }), sessions: new Map([[worker, { turns }]]),
  } as never });
  let wall = Date.now();
  let observation: ReturnType<typeof truth> | undefined;
  const registry = Object.assign(bus, {
    list: () => [],
    async submitInstruction(_session: string, message: string) {
      if (message === "uncertain") throw new Error("synthetic submission failure");
      return { state: "undelivered", hold: "worker-terminal", detail: "The worker is terminal and cannot consume this instruction", at: stamp };
    },
    get(key: string) {
      if (key !== worker) throw Object.assign(new Error(`Session ${key} was not found`), { code: "SESSION_NOT_FOUND" });
      return row;
    },
    workerTruth: () => observation ?? truth(working), isStopRequested: () => false,
    async waitForWorkerResults(targets: Parameters<typeof waits.waitForWorkerResults>[0], ms: number, max: number) {
      const result = await waits.waitForWorkerResults(targets, ms, max);
      if (result.timedOut) wall += ms;
      return result;
    },
  });
  const instructions = new InstructionQueue(registry as never, bindings, store);
  instructions.start();
  let onEvent!: (e: unknown, ack: unknown) => void;
  let onHandoff: (args: unknown, result: unknown) => void;
  let onBudget: (id: string, value: unknown) => void;
  const coordination = {
    getSubject: () => subject, listSubjects: () => [subject],
    workerEventSummary: () => ({ lastOrdinal: 1 }),
    projectEvents: ({ cursor = 0 }) => ({ events: cursor < 1 ? [event] : [], hasMore: false }),
    onEventSubmitted(fn: typeof onEvent) { onEvent = fn; return () => {}; },
    onHandoffCommitted(fn: typeof onHandoff) { onHandoff = fn; return () => {}; },
    onBudgetUpdate(fn: typeof onBudget) { onBudget = fn; return () => {}; },
  };
  const producer = new OrchestratorNotificationProducer({ registry, controllers, inbox, coordination: coordination as never });
  await producer.start();
  const transcripts = new ThreadTranscriptStore(root);
  const attention = new OrchestratorAttentionControlPlane({ bindings, inbox, registry, transcripts,
    coordination: coordination as never, store: new OrchestratorAttentionStore(root) });
  const delivery = new OrchestratorNotificationDelivery({ controllers, inbox, registry, instructions,
    noticeFiles: new OrchestratorNoticeFiles(root) });
  const notifications = new OrchestratorNotificationControlPlane({ bindings, inbox, registry: registry as never, attention, delivery });
  const agentControl = new AgentControlService(registry as never, bindings, transcripts, undefined, {
    notifications: inbox, now: () => wall, workerCoordination: coordination as never,
  });
  const options = { notifications, attention, agentControl, instructions };
  const seedTree = await tree();
  let previous = seedTree;
  const steps: unknown[] = [];
  async function step(method: string, params: Record<string, unknown>, random = 0, invalid = false) {
    ids = [];
    uuid = id(random || 90);
    let response: unknown;
    try {
      if (method === "launch.prepare") {
        response = await instructions.prepareLaunch({ actorSessionId, target: row, message: "first", instructionId: id(80) });
      } else if (method === "launch.recover") {
        await instructions.recoverLaunchInstructions(async key => (await transcripts.readCompletionLedger(key)).canonicalTurns);
      } else if (method === "session.update") {
        observation = params as unknown as ReturnType<typeof truth>;
        bus.notifySessionUpdate(worker);
        await producer.start();
        observation = undefined;
      } else if (method === "budget") {
        onBudget(worker, params);
        await producer.start();
      } else if (method === "schedule") {
        const scheduling = new OrchestratorAttentionScheduling({ attention, inbox, registry: registry as never, instructions });
        await scheduling.start();
        scheduling.stop();
      } else if (method === "enqueue.broker") {
        response = await instructions.enqueueBroker(params as never);
      } else if (method === "flush") {
        response = await instructions.flush(worker);
      } else if (method === "instruction.state") {
        bus.notifyInstructionState(params as never);
        await instructions.drain();
      } else if (method === "worker.event") {
        onEvent(params, { code: "accepted" });
        await producer.start(); // barrier on the actual producer's observation tail
      } else if (method === "handoff") {
        onHandoff({}, params);
        await producer.start();
      } else {
        const handler = agentMethods[method] ?? fleetMethods[method]!;
        response = await handler({ options } as never, {} as never, { type: "request", id: 1, method, params });
      }
      if (invalid) throw new Error("expected error");
    } catch (e) {
      if (!invalid || !(e instanceof Error) || e.message === "expected error") throw e;
      response = { code: "code" in e ? e.code : "INVALID_REQUEST", message: e.message };
    }
    if (random) {
      if (method === "agent.worker.wait") ids.unshift(uuid);
      else ids.push(uuid);
    }
    // Drain the real sidecar projection at this cut, with no background timer pending.
    if (!invalid) {
      await delivery.start();
      delivery.stop();
    }
    const current = await tree();
    const changes: Record<string, File | { append: string } | null> = {};
    for (const path of new Set([...Object.keys(previous), ...Object.keys(current)])) {
      const prior = previous[path], file = current[path];
      if (JSON.stringify(prior) === JSON.stringify(file)) continue;
      // Preserve every byte while storing each appended journal row only once.
      changes[path] = prior?.body && file?.mode === prior.mode && file.body?.startsWith(prior.body)
        ? { append: file.body.slice(prior.body.length) } : file ?? null;
    }
    steps.push({ method, params, ids, response, invalid, working, changes });
    previous = current;
  }
  const actor = { actorSessionId };
  const targets = [{ sessionId: worker, completionTarget: 1 }];
  await step("agent.notifications.configure", { ...actor, policy: { wake: "off", quietMinutes: 5 } });
  await step("agent.notifications.configure", { ...actor, policy: { coalesceMs: 42, ignored: 5 } });
  await step("agent.notifications.configure", actor);
  await step("agent.notifications.notice", actor);
  await step("agent.notifications.notice", actor);
  const arm = { ...actor, mutationId: id(30), targets, objective: "  wait ✓ ", nextAction: " follow up ",
    reviewAt: "2026-12-16T00:00:00.000Z" };
  await step("agent.attention.arm", arm, 100);
  await step("agent.attention.arm", arm);
  await step("agent.attention.arm", { ...arm, nextAction: "changed" }, 0, true);
  await step("agent.attention.arm", { ...arm, mutationId: id(31) }, 0, true);
  await step("agent.attention.arm", { ...arm, targets: [...targets, ...targets], reviewAt: "no" }, 0, true);
  const read = { ...actor, attentionEpoch: id(100), kinds: ["intervention"] };
  await step("agent.notifications.read", read, 101);
  await step("agent.notifications.read", { ...read, attentionReceiptId: id(101) }, 102);
  await step("agent.notifications.read", { ...read, attentionReceiptId: id(101) }, 103);
  await step("agent.notifications.read", { ...read, attentionReceiptId: id(999) }, 0, true);
  await step("agent.notifications.read", { ...actor, acknowledgeThrough: 1 });
  const cancel = { ...actor, epoch: id(100), reason: " done  " };
  await step("agent.attention.cancel", cancel);
  await step("agent.attention.cancel", cancel);
  await step("agent.notifications.read", read, 0, true);
  await step("agent.attention.arm", { ...arm, mutationId: id(32), previousEpoch: id(100) }, 104);
  await step("agent.attention.cancel", { ...actor, epoch: id(104) });
  await step("agent.instruction.list", { targetSessionId: worker, ack: true });
  await step("instruction.state", { sessionId: worker, instructionId: id(40), state: "acknowledged", at: stamp, turn: 1 });
  const withdraw = { targetSessionId: actorSessionId, instructionId: id(42), messageId: id(43),
    reason: " operator request ", authority: { path: "/mandate", sha256: "a".repeat(64) } };
  await step("fleet.instruction.withdraw", { ...withdraw, authority: { path: "relative", sha256: "bad" } }, 0, true);
  await step("fleet.instruction.withdraw", { ...withdraw, messageId: id(44) });
  await step("fleet.instruction.withdraw", withdraw);
  await step("fleet.instruction.withdraw", withdraw);
  await step("fleet.instruction.withdraw", { ...withdraw, targetSessionId: worker, instructionId: id(40), messageId: id(41) });
  const wait = { ...actor, targets, timeoutSeconds: 1 };
  working = true;
  await step("agent.worker.wait", wait, 105);
  await step("agent.worker.wait", { ...wait, settleOnIntervention: true }, 106);
  working = false;
  await step("agent.worker.wait", wait, 107);
  await step("worker.event", event);
  const progress = { ...event, eventId: "progress1", kind: "PROGRESS", continuation: "continuing" };
  await step("worker.event", progress);
  await step("worker.event", { ...progress, eventId: "progress2", summary: "updated\nprogress" });
  await step("handoff", { handoff: { recipient: { controllerId: cid }, handoffId: id(64), directive: "Take over", manifest: [{ workerId: worker }] } });
  await step("agent.notifications.read", { ...actor, acknowledgeThrough: 99 });
  await step("worker.event", event);
  await step("agent.attention.arm", { ...arm, mutationId: id(33), previousEpoch: id(104) }, 108);
  await step("schedule", {});
  await step("schedule", {});
  const attentionRead = { ...actor, attentionEpoch: id(108) };
  await step("agent.notifications.read", attentionRead, 109);
  await step("agent.notifications.read", { ...attentionRead, attentionReceiptId: id(109) }, 110);
  await step("schedule", {});
  await step("agent.attention.arm", { ...arm, mutationId: id(34), previousEpoch: id(108), reviewAt: stamp }, 111);
  await step("schedule", {});
  const broker = { ...actor, targetSessionId: worker, message: " hello ", messageId: id(71) };
  await step("enqueue.broker", broker, 112);
  await step("enqueue.broker", broker);
  await step("enqueue.broker", { ...broker, message: "uncertain", messageId: id(72) }, 113);
  await step("flush", {});
  await step("enqueue.broker", { ...broker, message: "behind", messageId: id(73) }, 114);
  await step("fleet.instruction.withdraw", { ...withdraw, targetSessionId: worker, instructionId: id(113), messageId: id(72) });
  await step("instruction.state", { sessionId: worker, instructionId: id(40), state: "rendered", at: stamp });
  await step("agent.attention.cancel", { ...actor, epoch: id(111) });
  await step("agent.notifications.configure", { ...actor, policy: { wake: "steering-only" } });
  const blocked = { ...truth(true), state: "blocked-modal", detail: "modal", modal: { kind: "permission", fingerprint: "blocked" } };
  await step("session.update", blocked);
  await step("session.update", blocked);
  const stalled = { ...truth(true), state: "stalled", detail: "no progress" };
  for (const seconds of [301, 320, 615]) await step("session.update", { ...stalled, stalledForSeconds: seconds });
  for (const state of ["soft-pending", "soft-notified"]) await step("budget", { revision: 3, enforcement: { state } });
  await step("agent.notifications.read", { ...actor, acknowledgeThrough: 999 });
  await step("agent.notifications.read", { ...actor, attentionReceiptId: id(109) }, 0, true);
  await step("agent.notifications.configure", { ...actor, policy: { quietMinutes: 0, wake: "invalid" } }, 0, true);
  await step("agent.worker.wait", { ...wait, timeoutSeconds: 0 }, 0, true);
  await step("launch.prepare", {});
  await step("launch.prepare", {});
  await step("launch.recover", {});
  await step("agent.thread.enqueue", { ...actor, targetSessionId: worker, message: "  later ", messageId: id(81) }, 115);
  // Old epochs, malformed parameters and missing principals cannot write.
  const unbound = { actorSessionId: id(900) };
  await step("agent.notifications.notice", unbound);
  await step("agent.notifications.peek", unbound);
  await step("agent.notifications.configure", { ...unbound, policy: { wake: "all" } }, 0, true);
  await step("agent.notifications.read", { ...unbound, acknowledgeThrough: 12 }, 0, true);
  await step("agent.notifications.read", { ...attentionRead, acknowledgeThrough: 12 }, 0, true);
  await step("agent.notifications.read", { ...actor, acknowledgeThrough: Number.MAX_SAFE_INTEGER + 1 }, 0, true);
  await step("agent.notifications.configure", { ...actor, policy: { coalesceMs: 1.5 } }, 0, true);
  await step("agent.attention.arm", { ...arm, ...unbound }, 0, true);
  await step("agent.attention.cancel", { ...actor, epoch: id(108) }, 0, true);
  await step("agent.attention.cancel", { ...actor, epoch: id(111), extra: 1 }, 0, true);
  await step("agent.worker.wait", { ...wait, targets: [{ sessionId: id(910), completionTarget: 1 }] }, 0, true);
  await step("fleet.instruction.withdraw", { ...withdraw, instructionId: id(911) });
  await step("fleet.instruction.withdraw", { ...withdraw, reason: "   ", extra: null }, 0, true);
  await step("agent.instruction.list", { targetSessionId: worker, ack: id(40) });
  // A page may be processed after a newer receipt. Coverage never regresses.
  await step("agent.attention.arm", { ...arm, mutationId: id(35), previousEpoch: id(111) }, 116);
  const reopened = { ...actor, attentionEpoch: id(116) };
  await step("agent.notifications.read", reopened, 117);
  await step("agent.notifications.read", reopened, 118);
  await step("agent.notifications.read", { ...reopened, attentionReceiptId: id(118) }, 119);
  await step("agent.notifications.read", { ...reopened, attentionReceiptId: id(117) }, 120);
  await step("agent.attention.cancel", { ...actor, epoch: id(116) });
  // Derive a full inbox from a single seed envelope. Compare the seed hash and
  // both resulting lines without committing another 200 repeated records.
  const log = "orchestration/orchestrator-notifications-v1.jsonl";
  const template = JSON.parse(seedTree[log]!.body!.split("\n")[0]!);
  let full = "";
  for (let cursor = 1; cursor <= 200; cursor++) {
    template.recordId = id(1000 + cursor);
    Object.assign(template.notification, { id: id(2000 + cursor), cursor, kind: [5, 12].includes(cursor) ? "progress" : "risk",
      dedupeKey: `event:e${cursor}` });
    full += JSON.stringify(template) + "\n";
  }
  await writeFile(inbox.path, full);
  await inbox.load();
  ids = [];
  onEvent({ workerId: worker, eventId: "new", kind: "RISK", summary: "risk", severity: "warning" }, { code: "accepted" });
  await producer.start();
  const capacity = { ids, seedSha256: crypto.createHash("sha256").update(full).digest("hex"),
    suffix: (await readFile(inbox.path, "utf8")).slice(full.length) };
  producer.stop();
  instructions.stop();
  await writeFile(output, "{\n" + [
    `"capacity":${JSON.stringify(capacity)}`, `"stamp":${JSON.stringify(stamp)}`, `"seed":${JSON.stringify(seedTree)}`,
    `"steps":[\n${steps.map(step => JSON.stringify(step)).join(",\n")}\n]`,
  ].join(",\n") + "\n}\n");
  console.log(`Generated ${steps.length} cuts`);
} finally {
  mock.timers.reset();
  crypto.randomUUID = randomUUID;
  syncBuiltinESMExports();
  await rm(root, { recursive: true, force: true });
}
