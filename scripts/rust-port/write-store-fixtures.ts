// Run from the repository root with node --import tsx scripts/rust-port/write-store-fixtures.ts.
// The Rust schema snapshot is generated from Zod inputs in the same pass as the fixtures.
import { z } from "zod";
import { appendFile, cp, mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { BrokerEventSchema, BrokerEventTypeSchema } from "../../src/domain/events.js";
import { SessionRecordSchema } from "../../src/domain/session.js";
import { ThreadEventSchema } from "../../src/domain/thread.js";
import { AgentActivitySchema } from "../../src/domain/agent-activity.js";
import { InstructionRecordSchema } from "../../src/domain/instruction.js";
import * as C from "../../src/domain/worker-coordination.js";
import { WorkerHandoffSchema } from "../../src/domain/worker-handoff.js";
import { schemaVersionField } from "../../src/domain/control-plane.js";
import { NotificationLogRecordSchema, readNotificationLog } from "../../src/persistence/orchestrator-notification-log.js";
import { NotificationPolicySchema } from "../../src/domain/orchestrator-notification.js";
import { OrchestratorBindingSchema, OrchestratorBindingResetSchema } from "../../src/domain/orchestrator.js";
import { StrigoiStateSchema } from "../../src/domain/strigoi.js";
import * as F from "../../src/domain/fleet-preferences.js";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Journal } from "../../src/persistence/journal.js";
import { SessionStore } from "../../src/persistence/session-store.js";
import { FLEET_NVIM_LAYOUT_KEY, FLEET_PROJECT_MIGRATION_KEY, FleetPreferenceStore } from "../../src/persistence/fleet-preference-store.js";
import { FleetDetachStore } from "../../src/persistence/fleet-detach-store.js";
import { OrchestratorStore } from "../../src/persistence/orchestrator-store.js";
import { OrchestratorNotificationStore } from "../../src/persistence/orchestrator-notification-store.js";
import { WorkerCoordinationStore } from "../../src/persistence/worker-coordination-store.js";
import { DurableLeaseRecordSchema, LeaseStore } from "../../src/persistence/lease-store.js";
import { WorkerLedgerStore } from "../../src/persistence/worker-ledger-store.js";
import { InstructionStore } from "../../src/persistence/instruction-store.js";
import { indexedInstructionReceipt, InstructionTargetIndex } from "../../src/persistence/instruction-target-index.js";
import { ThreadTranscriptStore } from "../../src/persistence/thread-transcript-store.js";
import { ClaudeConversationBindingSchema, ClaudeConversationBindingStore } from "../../src/persistence/claude-conversation-bindings.js";
import { CodexConversationBindingStore } from "../../src/persistence/codex-conversation-bindings.js";
import { AgentActivityStore } from "../../src/persistence/agent-activity-store.js";
import { migrateLegacyWorkerSessions } from "../../src/persistence/migrations/0001-worker-coordination.js";
import { parseCodexTurn, parseCodexAbort, parseNativeActivity, ClaudeTurnStops } from "../../src/persistence/thread-transcript-lines.js";

// Private envelopes mirror the TS stores. Nested records use the original domain
// schemas. Keep one generated line per contract for reviewable schema diffs.
const header = { eventId: z.uuid(), persistedAt: z.iso.datetime() };
const reference = z.strictObject({ sha256: z.string().regex(/^[a-f0-9]{64}$/) });
const target = z.object({ instructionId: z.string().min(1), expectedTurn: z.number().int().positive(), renderedAt: z.iso.datetime() });
const path = z.string().startsWith("/");
const count = z.number().int().nonnegative();
const hash = z.string().regex(/^[a-f0-9]{64}$/);
const segment = z.object({ id: count, last: count, bytes: count, hash });
const legacyHealth = z.strictObject({ sequence: count, dropped: count });
const schemas = {
  legacyHealth,
  claudeBinding: ClaudeConversationBindingSchema,
  codexBinding: z.strictObject({
    sessionId: z.uuid(), nativeSessionId: z.string().min(1), transcriptPath: z.string().min(1), cwd: z.string().min(1),
    launchIdentity: z.strictObject({ id: z.string().min(1), textHash: hash.optional() }).optional(),
  }),
  manifest: legacyHealth.extend({ version: z.literal(2), through: count, active: count, sealed: z.array(segment), retiredBytes: count,
    retiredHash: hash, torn: z.string().optional(), migrating: z.boolean().optional(), migrationTarget: count.min(1).max(2 ** 20).optional(),
    reclaim: z.array(segment).optional(), migrated: segment.extend({ copyHash: hash }).optional(), pendingGap: z.boolean().optional() }),
  broker: BrokerEventSchema, thread: ThreadEventSchema, activity: AgentActivitySchema,
  instruction: InstructionRecordSchema, notification: NotificationLogRecordSchema, policy: NotificationPolicySchema,
  binding: OrchestratorBindingSchema, reset: OrchestratorBindingResetSchema,
  resident: z.strictObject({ revision: z.number().int().positive(), mutationId: z.string().min(1),
    requestHash: z.string().regex(/^[a-f0-9]{64}$/), state: StrigoiStateSchema }),
  ledger: z.object({ sessionId: z.uuid(), completedTurns: z.number().int().nonnegative(), canonicalTurns: z.number().int().nonnegative(),
    providerOccurredThrough: z.iso.datetime().optional(), turns: z.array(ThreadEventSchema).max(64),
    lastNativeTurn: ThreadEventSchema.optional(), instructionTargets: z.array(target).max(64) }),
  legacy: z.object({ ...header, schemaVersion: z.literal(1).optional(), recordType: z.literal("session.snapshot"), record: SessionRecordSchema }),
  deletion: z.object({ ...header, schemaVersion: z.literal([1, 2]).optional(), recordType: z.literal("session.deleted"), sessionId: z.uuid() }),
  snapshot: z.object({ ...header, schemaVersion: z.literal(2), recordType: z.literal("session.snapshot"), snapshot: SessionRecordSchema.extend({
    providerInstructions: z.union([reference, SessionRecordSchema.shape.providerInstructions]),
    launchRecord: z.union([reference, SessionRecordSchema.shape.launchRecord]),
  }) }),
  lease: z.object({ schemaVersion: schemaVersionField, recordType: z.literal("lease.snapshot"), ...header, state: DurableLeaseRecordSchema }),
  coordination: z.object({ schemaVersion: z.literal(1), recordType: z.literal("worker-coordination.transaction"),
    transactionId: z.uuid(), persistedAt: z.iso.datetime(), subjects: z.array(C.OwnershipSubjectSchema).default([]),
    events: z.array(C.StoredWorkerEventSchema).default([]), checkpoints: z.array(C.CheckpointRequestSchema).default([]),
    audits: z.array(C.OwnershipAuditRecordSchema).default([]), liveness: z.array(C.ControllerLivenessSchema).default([]),
    handoffs: z.array(WorkerHandoffSchema).default([]), receipts: z.array(C.MutationReceiptSchema).default([]) }),
  detach: z.object({ recordType: z.enum(["fleet.detach", "fleet.detach.clear"]), ...header, identity: F.FleetDetachIdentitySchema, sessionId: z.uuid() }),
  fleet: z.discriminatedUnion("recordType", [
    z.object({ recordType: z.literal("fleet.launch-profile"), ...header, cwd: path, profile: F.FleetLaunchProfileSchema }),
    z.object({ recordType: z.literal("fleet.folder-collapse"), ...header, key: path, disposition: F.FleetFolderDispositionSchema }),
    z.object({ recordType: z.literal("fleet.nvim-layout"), ...header, key: z.literal(FLEET_NVIM_LAYOUT_KEY), enabled: z.boolean() }),
    z.object({ recordType: z.literal("fleet.project"), ...header, root: path, registered: z.boolean() }),
    z.object({ recordType: z.literal("fleet.project-migration"), ...header, key: z.literal(FLEET_PROJECT_MIGRATION_KEY) }),
    z.object({ recordType: z.literal("fleet.visit"), ...header, preferences: F.FleetVisitPreferencesSchema }),
  ]),
};

function schemaInput(schema: z.ZodType) {
  const result = z.toJSONSchema(schema, { io: "input", unrepresentable: "any", override({ zodSchema, jsonSchema }) {
    const def = zodSchema._zod.def;
    if (def.type === "string" && def.checks?.some(check => check._zod.def.check === "overwrite")) jsonSchema["x-trim"] = true;
    if (jsonSchema.format === "uuid" || jsonSchema.format === "date-time") delete jsonSchema.pattern;
    delete jsonSchema.description;
  } });
  delete result.$schema;
  return result;
}

const schemaEntries = Object.entries(schemas).map(([name, schema]) => JSON.stringify(name) + ":" + JSON.stringify(schemaInput(schema)));

const at = "2026-12-15T00:00:00.000Z";
const id = (n: number) => "00000000-0000-4000-8000-" + String(n).padStart(12, "0");
const worker = id(1), other = id(2), parent = id(3), run = id(4), resident = id(5);
let counter = 100;
const options = { now: () => at, idFactory: () => id(++counter) };
const root = await mkdtemp(join(tmpdir(), "r2-store-"));
const expected: Record<string, unknown> = {};
const nested = (value: unknown) => Array.from({ length: 130 }).reduce<unknown>(item => [item], value);
const receipt = (result: unknown) => ({ mutationId: "mutation", operation: "handoff" as const, recordedAt: at, result });
const suffix = (file: string) => appendFile(file, Buffer.from([123, 34, 120, 34, 58, 34, 0xf0, 0x9f]));
const row = (file: string, value: unknown) => appendFile(file, JSON.stringify(value) + "\n");
const controller = C.ControllerIdentitySchema.parse({ controllerId: "orchestrator:fleet", familyId: "orchestrator:fleet", scope: { kind: "fleet", scopeId: "fleet" } });

async function catalog() {
  const events = new Journal(root);
  for (const type of BrokerEventTypeSchema.options) {
    await events.append({ id: options.idFactory(), type, sessionId: worker, occurredAt: at, data: { value: 0.000001, name: "line\n🚀" } });
  }
  const store = new SessionStore(root, options);
  const old = { provider: "codex", cwd: "/work/π", detached: true, sandbox: "read-only", id: other, createdAt: at, updatedAt: at,
    executionState: "exited", attachmentState: "detached", pid: 0, exitCode: 0, childIds: [], legacyExtra: true };
  await mkdir(join(root, "sessions"));
  await row(store.path, { eventId: id(20), persistedAt: at, recordType: "session.snapshot", record: old });
  await row(store.path, { eventId: id(21), persistedAt: at, schemaVersion: 1, recordType: "session.snapshot", record: { ...old, id: id(6) } });
  await store.delete(id(6));
  const live = SessionRecordSchema.parse({ ...old, id: worker, executionState: "active", attentionState: "working", pid: 101, exitCode: null,
    providerInstructions: "  Keep α and 🚀 in order. \ud83d \ufdd0d83d ", parentSessionId: parent, launchRecord: { mode: "launch", executable: "codex", args: ["--demo"],
      resolvedAt: at, cwd: old.cwd, cyberdeckEnv: { CYBERDECK_WORKER_MODE: "normal" }, inheritedEnvCount: 7, truncated: false } });
  await store.put(live);
  await store.put({ ...live, latestPreview: "ready" });
  await appendFile(store.path, "\n");
  await suffix(store.path);
  const sessions = await store.load();
  expected.sessions = sessions;
  const registrations: unknown[] = [];
  const migration = await migrateLegacyWorkerSessions({ sessions, resolveStableController: async() => controller, coordination: {
    getSubject: () => undefined,
    async registerSubject(input) {
      registrations.push(input);
      return { mutationId: input.mutationId, operation: "register", idempotentReplay: false,
        outcomes: [{ subjectId: input.subjectId, code: input.controller ? "ACQUIRED" : "ORPHANED" }] };
    },
  } });
  expected.migration = { registrations, migration };
}

async function fleet() {
  const prefs = new FleetPreferenceStore(root);
  await prefs.set("/work", { provider: "codex", model: "model", effort: "high", isolation: "shared" });
  await prefs.setFolderDisposition("/work", { collapsed: false, expanded: true });
  await prefs.setNvimLayout(false);
  await prefs.setProject("/work", true);
  await prefs.setProject("/gone", false);
  await prefs.completeProjectMigration();
  await prefs.setVisitPreferences({ view: "unread", lifecycleInitialized: true,
    lifecycle: { [worker]: { generation: 3, acknowledgedGeneration: 0, presence: "absent", notice: { generation: 3, kind: "failed", occurredAt: at } } },
    replies: { [worker]: { seen: null, latest: "three", generation: 3, canonicalTurns: 1 } } });
  await prefs.setVisitPreferences({ replies: { [worker]: { seen: "two", latest: "two", generation: 2, canonicalTurns: 9 } },
    lifecycle: { [worker]: { generation: 3, acknowledgedGeneration: 2, presence: "present" } } });
  for (const project of ["/abc-", "/z", "/é", "/abc_", "/A", "/ä", "/a", "/É"]) await prefs.setProject(project, true);
  // This store has no clock/ID injection. Normalize only the generated envelopes.
  const lines = (await readFile(prefs.path, "utf8")).trim().split("\n")
    .map((line, i) => JSON.stringify({ ...JSON.parse(line), eventId: i < 8 ? options.idFactory() : id(800 + i), persistedAt: at }));
  await writeFile(prefs.path, lines.join("\n") + "\n");
  for (const view of ["workers", "projects", "runtime", "attention"]) {
    await row(prefs.path, { recordType: "fleet.visit", eventId: options.idFactory(), persistedAt: at, preferences: { view } });
  }
  await suffix(prefs.path);
  expected.projectOrder = await prefs.listProjects();
  expected.fleet = { projects: Object.fromEntries(await prefs.projectDispositions()), profiles: await prefs.list(),
    folders: await prefs.listFolderDispositions(), enabled: await prefs.nvimLayoutEnabled(), migrated: await prefs.projectMigrationCompleted(),
    visit: await prefs.visitPreferences() };
  const detach = new FleetDetachStore(root, options);
  await detach.record("operator", worker);
  await detach.record("operator", other);
  await detach.clear("operator", worker);
  await detach.record("peer", worker);
  await detach.clear("peer", worker);
  await suffix(detach.path);
  expected.detaches = { operator: await detach.latestSessionId("operator"), peer: await detach.latestSessionId("peer") };
}

async function bindings() {
  const store = new OrchestratorStore(root);
  const ordinary = { key: "fleet", sessionId: parent, provider: "codex", cwd: "/work", sandbox: "read-only", scope: { kind: "fleet" },
    grant: { subjectSessionId: parent, capabilities: ["thread.read"], scope: { kind: "fleet" } }, createdAt: at, updatedAt: at };
  await store.put(OrchestratorBindingSchema.parse(ordinary));
  await store.put(OrchestratorBindingSchema.parse({ ...ordinary, key: "old" }));
  await store.reset("old", at);
  await row(store.path, { ...ordinary, key: "fleet:peer:" + other, sessionId: other, grant: { ...ordinary.grant, subjectSessionId: other,
    capabilities: ["thread.read", "worker.start.cursor"] } });
  const activeBinding = { ...ordinary, key: "resident:strigoi", kind: "resident", sessionId: resident,
    resident: { name: "strigoi", incarnation: 1 }, grant: { ...ordinary.grant, subjectSessionId: resident } };
  const first = await store.strigoi.compareAndSwap(0, "fixture", StrigoiStateSchema.parse({ schemaVersion: 1, revision: 1, desired: "enabled", incarnation: 1,
    selection: { provider: "codex", model: "model", cwd: "/work" }, activeBinding, activeGeneration: 1, retainedSessionIds: [resident, id(38)], updatedAt: at }));
  await store.strigoi.compareAndSwap(1, "update", { ...first, revision: 2, retainedSessionIds: [resident] });
  await suffix(store.strigoi.path);
  expected.resident = { state: await store.strigoi.read(), pins: [...await store.strigoi.retentionPins()] };
  await suffix(store.path);
  expected.bindings = await store.list();
}

async function mailbox() {
  const store = new InstructionStore(root);
  const first = InstructionRecordSchema.parse({ id: id(7), actorSessionId: parent, targetSessionId: worker, message: "  resume ",
    logicalRecipient: { kind: "resident", key: "resident:strigoi" }, status: "queued", createdAt: at, updatedAt: at, messageId: id(8) });
  await store.put(first);
  await store.put({ ...first, id: id(9), targetSessionId: other, status: "completed" });
  const receipt = { instructionId: first.id, originalActorSessionId: parent, originalTargetSessionId: worker, transitionId: "cut",
    incarnation: 2, generation: 1, effectiveActorSessionId: parent, effectiveTargetSessionId: other, at };
  await store.put({ ...first, continuations: [receipt] });
  await row(store.path, { ...first, id: id(10), status: "delivered", hop: undefined, old: true });
  await suffix(store.path);
  expected.instructions = { all: await store.list(), unsettled: await store.listUnsettled(), byTarget: await store.list(other) };
  store.close();

  const threads = new ThreadTranscriptStore(root, { ...options, maxBytes: 1300 });
  await threads.append({ sessionId: worker, kind: "prompt", source: "human", text: "launch", data: { initial: true, instructionId: id(7) } });
  await threads.append({ sessionId: worker, kind: "instruction", source: "orchestrator",
    data: { instructionId: id(7), expectedTurn: 1, instructionState: "rendered" } });
  await threads.append({ sessionId: other, kind: "output", source: "worker", text: "output" });
  await threads.append({ sessionId: other, kind: "lifecycle", source: "broker", data: { turnLedgerRetired: true } });
  for (const [i, transport] of ["provider-native", "terminal-replay-fallback", "broker-lifecycle"].entries()) {
    await threads.append({ sessionId: worker, kind: "turn", source: "provider", text: "done ✓", data: {
      turnNumber: i + 1, semanticTurnId: "codex:turn-" + i, transport, provider: "codex", providerOccurredAt: at } });
  }
  await appendFile(threads.path, "\n{malformed}\n");
  await suffix(threads.path);
  const reopened = new ThreadTranscriptStore(root);
  const ledger = await reopened.readCompletionLedger(worker);
  // No retained transcript for this session. TS elision cuts the leading emoji in half.
  const sessionId = id(71);
  const turn = ThreadEventSchema.parse({ sessionId, id: id(72), kind: "turn", source: "provider", cursor: 1, occurredAt: at,
    text: "🚀" + "x".repeat(5999), data: { transport: "provider-native", semanticTurnId: "codex:split", turnNumber: 1 } });
  await new WorkerLedgerStore(root).write(sessionId, { completedTurns: 1, canonicalTurns: 1, turns: [turn], lastNativeTurn: turn,
    instructionTargets: [{ expectedTurn: 1, renderedAt: at, instructionId: id(7) }] });
  expected.rotated = await new ThreadTranscriptStore(root).readCompletionLedger(sessionId);
  expected.threads = { all: await reopened.changes(), page: await reopened.read(worker, 1, 3), ledger,
    stored: await new WorkerLedgerStore(root).read(worker), receipt: indexedInstructionReceipt(first, ledger) };
}

async function ownership() {
  const leases = new LeaseStore(root, options);
  const state = DurableLeaseRecordSchema.parse({ lease: { leaseId: id(15), repositoryPath: "/repo", worktreePath: "/tree", state: "held", acquiredAt: at },
    access: "workspace-write", canonicalRepositoryPath: "/repo", canonicalWorktreePath: "/tree", canonicalKey: "a:b", fencingToken: 1,
    ownerKey: "owner", lastRenewedAt: at });
  await leases.append(state);
  await leases.append({ ...state, fencingToken: 2, lease: { ...state.lease, state: "released", releasedAt: at } });
  await suffix(leases.path);
  expected.leases = await leases.load();
  const store = new WorkerCoordinationStore(root, options);
  await row(store.path, { schemaVersion: 1, recordType: "worker-coordination.transaction", transactionId: id(16), persistedAt: at });
  const subject = C.OwnershipSubjectSchema.parse({ subjectId: worker, subjectKind: "worker", origin: { creatorControllerId: controller.controllerId,
    creatorSessionId: parent, taskId: "a", threadId: "a", createdAt: at }, resources: { eventStreamId: "events", sessionId: worker }, lifecycle: "working",
    lease: { leaseId: id(17), version: 1, state: "active", controller, issuedAt: at, renewedAt: at, expiresAt: at }, updatedAt: at });
  const events = C.WorkerEventKindSchema.options.map((kind, i) => C.StoredWorkerEventSchema.parse({ eventId: "event-" + i, sequence: i + 1, workerId: worker,
    taskId: "a", controllerLeaseVersion: 1, kind, severity: "info", interventionRequired: false, summary: "Status " + kind,
    structuredFacts: { array: [null, false, 2, "done"] }, continuation: "continuing", timestamp: at, ordinal: C.WorkerEventKindSchema.options.length - i, receivedAt: at, submissionHash: "a".repeat(64), state: "active" }));
  const audit = C.OwnershipAuditRecordSchema.parse({ auditId: id(18), mutationId: "mutation", operation: "handoff", subjectId: worker, actor: controller,
    occurredAt: at, reason: "test", outcome: "ok" });
  const handoff = WorkerHandoffSchema.parse({ handoffId: id(19), recipient: controller, recipientSessionId: parent, issuedBy: controller, directive: "  Test ",
    manifest: [{ workerId: worker, taskId: "a", lifecycle: "working" }], issuedAt: at, state: "pending" });
  const checkpoint = C.CheckpointRequestSchema.parse({ correlationId: "checkpoint", workerId: worker, controllerLeaseVersion: 1,
    requestedBy: controller, state: "pending", requestedAt: at });
  await store.append({ subjects: [subject], events, checkpoints: [checkpoint], handoffs: [handoff], audits: [audit],
    liveness: [{ controller, state: "connected", observedAt: at, reason: "ok" }], receipts: [receipt(nested({ ok: true }))] });
  await store.append({ subjects: [{ ...subject, lifecycle: "done" }], events: [{ ...events[0]!, state: "closed" }],
    checkpoints: [{ ...checkpoint, state: "answered" }], audits: [audit], handoffs: [{ ...handoff, state: "consumed", consumedAt: at }] });
  await suffix(store.path);
  expected.coordination = await store.load();
  expected.evidence = await store.readEvidenceFor(new Set(), new Set(), controller.controllerId);
}

async function notifications() {
  const store = new OrchestratorNotificationStore(root, options);
  await store.load();
  const input = { controllerId: "inbox", kind: "progress", severity: "info", sessionId: worker, summary: "hello", wakeEligible: false } as const;
  const first = (await store.append({ ...input, dedupeKey: "progress" })).record!;
  await store.markDelivered("inbox", [first.id], "hook");
  await store.append({ ...input, summary: "second", dedupeKey: "progress" }, { dedupe: "replace" });
  const third = (await store.append({ ...input, kind: "risk", severity: "warning" })).record!;
  await store.acknowledgeIds("inbox", [third.id]);
  await store.markNoticed("inbox", 3);
  await store.setPolicy("inbox", NotificationPolicySchema.parse({ wake: "off" }));
  await store.append({ ...input, kind: "intervention", severity: "critical" });
  await store.markDelivered("inbox", (store.listPending("inbox", 0, 10)).map(v => v.id), "wait");
  // Exercise an actual capacity drop followed by a prefix acknowledgement.
  for (let i = 0; i < 201; i++) await store.append({ ...input, controllerId: "full" });
  await store.acknowledgeThrough("full", 199);
  let splitId = 850;
  const more = new OrchestratorNotificationStore(root, { ...options, idFactory: () => id(++splitId) });
  await more.load();
  await more.append({ ...input, controllerId: "split", summary: ("w: " + "x".repeat(508) + "🚀").slice(0, 512) });
  await suffix(store.path);
  await store.load();
  expected.inboxes = Object.fromEntries(store.controllers().map(c => [c, {
    pending: store.listPending(c, 0, 500), count: store.pendingCount(c), state: store.noticeState(c), policy: store.policy(c),
    dropped: store.dropped(c), filtered: store.listPending(c, 2, 20, { severities: ["critical"] }),
  }]));
}

async function activity() {
  const dir = join(root, "activity");
  const config = { maxBytes: 65536, maxAgeMs: 1000, now: () => Date.parse(at) };
  const store = await AgentActivityStore.open(dir, config);
  for (const [i, kind] of AgentActivitySchema.shape.kind.options.entries()) {
    await store.append({ schemaVersion: 1, eventId: options.idFactory(), sourceKey: (i % 3 === 0 ? "coordination:" : "source:") + i, runId: run,
      workerId: worker, sessionId: i % 2 === 0 ? worker : other, observedAt: i === 0 ? "2026-12-14T23:59:00.000Z" : at, kind,
      provenance: "broker", coverage: "complete-for-source", operation: "capture", outcome: "observed" });
  }
  await store.pin(run, true);
  await store.noteGap("dropped");
  await store.saveProjection("fixture-prefix", (await store.restoreProjection()).generation);
  await store.close();
  const reopened = await AgentActivityStore.open(dir, config);
  expected.activity = { health: reopened.health(), run: await reopened.read(run), session: await reopened.readSession(worker, 4, 5),
    projection: await reopened.restoreProjection() };
  await reopened.close();
}

async function nativeLines() {
  const frames = [
    { type: "event_msg", timestamp: at, payload: { type: "task_started", turn_id: "one" } },
    { type: "event_msg", timestamp: at, payload: { type: "task_complete", turn_id: "one", last_agent_message: "done" } },
    { type: "event_msg", payload: { type: "turn_aborted" } },
    { type: "system", subtype: "turn_duration", timestamp: at, uuid: "end" },
    { type: "assistant", timestamp: at, message: { role: "assistant", stop_reason: "end_turn", id: "a", content: [{ type: "text", text: " answer " }] } },
  ];
  const stops = new ClaudeTurnStops();
  expected.frames = frames.map((frame, i) => {
    const line = JSON.stringify(frame);
    const provider = i < 3 ? "codex" : "claude";
    const turn = parseCodexTurn(line, options.now) ?? parseCodexAbort(line, i, options.now);
    const completed = turn ? [turn] : stops.observe(line, options.now);
    return { line, provider, completed, activity: parseNativeActivity(provider, line, i, completed) };
  });
}

async function boundNative() {
  const scratch = await mkdtemp(join(tmpdir(), "r2-native-"));
  const cwd = "/work";
  const observations: Record<string, unknown> = {};
  try {
    await mkdir(join(root, "samples"));
    const threads = new ThreadTranscriptStore(scratch, { ...options, codexSessionsDirectory: scratch, claudeProjectsDirectory: scratch });
    for (const provider of ["codex", "claude"]) {
      const sessionId = provider === "codex" ? id(60) : id(61);
      const transcriptPath = join(root, "samples", provider + ".jsonl");
      const nativeSessionId = "fixture-" + provider;
      // The durable copy uses a stable, synthetic provider root. The live TS
      // projections below use the temporary tree only.
      const recorded = "/recorded/" + provider + ".jsonl";
      const input = { provider, sessionId, cwd, createdAt: at, turnNumber: 1 };
      if (provider === "codex") {
        await new CodexConversationBindingStore(root).record({ sessionId, nativeSessionId, cwd, transcriptPath: recorded });
        await new CodexConversationBindingStore(scratch).record({ sessionId, nativeSessionId, cwd, transcriptPath });
        await row(transcriptPath, { type: "session_meta", payload: { id: nativeSessionId, originator: "codex-tui", cwd, timestamp: at } });
        await row(transcriptPath, { type: "turn_context", timestamp: at, payload: { model: "example", effort: "high",
          developer_instructions: "[cyberdeck-native-session:" + sessionId + "]" } });
        await row(transcriptPath, { type: "response_item", payload: { type: "message", role: "user", content: [{ type: "input_text", text: "hello" }] } });
        await row(transcriptPath, { type: "event_msg", timestamp: at, payload: { type: "token_count", info: { total_token_usage: { input_tokens: 8, output_tokens: 4 } },
          rate_limits: { primary: { used_percent: 12 }, secondary: { used_percent: 37 } } } });
        await row(transcriptPath, { type: "event_msg", timestamp: at, payload: { type: "task_complete", turn_id: "one", last_agent_message: "output" } });
      } else {
        await new ClaudeConversationBindingStore(root, options).record({ sessionId,
          payload: { session_id: nativeSessionId, cwd, transcript_path: recorded } });
        await new ClaudeConversationBindingStore(scratch, options).record({ sessionId,
          payload: { session_id: nativeSessionId, cwd, transcript_path: transcriptPath } });
        await row(transcriptPath, { type: "user", message: { role: "user", content: "hello" } });
        await row(transcriptPath, { type: "assistant", timestamp: at, effort: "high", message: { model: "demo", role: "assistant",
          stop_reason: "end_turn", id: "answer", content: [{ type: "text", text: " yes " }] } });
        await row(transcriptPath, { type: "system", subtype: "turn_duration", uuid: "closed", timestamp: at });
      }
      await suffix(transcriptPath);
      const observed = await threads.observeProviderTurns(input);
      observations[provider] = { sessionId, nativeSessionId, cwd, messages: await threads.readTranscriptMessages(input),
        model: await threads.readObservedModel(input), weekly: await threads.readProviderBudgetTelemetry(input, "weekly"),
        session: await threads.readProviderBudgetTelemetry(input, "session"), turns: observed.turns,
        activity: observed.nativeActivity, evidence: observed.nativeActivityEvidence,
        evidenceJson: JSON.stringify(observed.nativeActivityEvidence) };
      const clean = await readFile(transcriptPath);
      await appendFile(transcriptPath, "\nbad\n");
      const next = provider === "claude" ? { type: "assistant", message: { model: "example" } } : { type: "turn_context", payload: { model: "new" } };
      await row(transcriptPath, next);
      if (provider === "codex") await row(transcriptPath, { type: "event_msg", timestamp: at,
        payload: { type: "token_count", info: { total_token_usage: { total_tokens: 321 } } } });
      await appendFile(transcriptPath, JSON.stringify({ ...next, message: { model: "torn" }, payload: { model: "torn" } }));
      expected[provider + "Damaged"] = { suffix: (await readFile(transcriptPath)).subarray(clean.length).toString(),
        model: await threads.readObservedModel(input), weekly: await threads.readProviderBudgetTelemetry(input, "weekly") };
      await writeFile(transcriptPath, clean);
    }
    expected.native = observations;
  } finally { await rm(scratch, { recursive: true, force: true }); }
}

// Exercise rejection paths through the TS readers, without writing corrupt
// rows into the representative tree. Rust replays these same minimal cases.
async function failures() {
  const cases: unknown[] = [];
  const scratch = await mkdtemp(join(tmpdir(), "r2-negative-"));
  try {
    for (const [file, read] of [
      [new WorkerCoordinationStore(scratch).path, () => new WorkerCoordinationStore(scratch).load()],
      [new LeaseStore(scratch).path, () => new LeaseStore(scratch).load()],
      [new OrchestratorNotificationStore(scratch).path, () => new OrchestratorNotificationStore(scratch).load()],
    ] as const) {
      const relative = file.slice(scratch.length + 1);
      await mkdir(join(file, ".."), { recursive: true });
      const first = JSON.parse((await readFile(join(root, relative), "utf8")).split("\n")[0]!);
      for (const lines of [
        [first, first], [""], ["{"], [{}], [{ ...first, schemaVersion: 9 }],
        [{ ...first, ignored: nested({ ok: true }) }], [{ ...first, ignored: nested({ schemaVersion: 7 }) }],
        ...(first.transactionId ? [[{ ...first, receipts: [receipt(nested({ schemaVersion: 2 }))] }]] : []),
        [{ ...first, ignored: { schemaVersion: 2 } }], [{ ...first, schemaVersion: "1" }],
        ...(first.state ? [[{ ...first, state: { ...first.state, schemaVersion: 2 } }]] : []),
        ...(first.notification ? [[{ ...first, notification: { ...first.notification, cursor: 2 } }]] : []),
      ]) {
        const body = lines.map(r => typeof r === "string" ? r : JSON.stringify(r)).join("\n") + "\n";
        await writeFile(file, body);
        const outcome = await read().then(() => ({ code: "OK" }), error => ({ code: error.code, line: error.line, message: error.message.replace(scratch, "<state>") }));
        cases.push({ relative, body, ...outcome });
      }
    }
    const inbox = new OrchestratorNotificationStore(scratch).path;
    const rust = "native/broker/tests/fixtures/store/rust";
    const bytes = await readFile(join(rust, inbox.slice(scratch.length + 1)));
    bytes[bytes.indexOf("done")] = 0xff;
    await writeFile(inbox, Buffer.concat([bytes, Buffer.from("{xyz")]));
    expected.damagedBytes = (await readNotificationLog(inbox)).completeBytes;
    const mailbox = new InstructionStore(scratch);
    const relative = mailbox.path.slice(scratch.length + 1);
    const original = JSON.parse(await readFile(join(rust, relative), "utf8"));
    for (const body of [JSON.stringify(original) + "\n" + JSON.stringify({ ...original, message: "rewrite" }) + "\n", "{\n", "{}\n"]) {
      await writeFile(mailbox.path, body);
      await mailbox.list().then(() => { throw Error("accepted bad instruction"); }, error => cases.push({ relative, body, message: error.message }));
    }
    mailbox.close();
    expected.failures = cases;
    const base = JSON.parse(await readFile(join(rust, "threads/semantic-transcript.jsonl"), "utf8"));
    const rebuilds = [];
    for (const spelling of ["1", "1.0", "1e0", "1.25", "1e16", "noTransport", "badTime"]) {
      const sessionId = id(900 + rebuilds.length);
      const data = { ...base.data, instructionTargets: [{ instructionId: id(7), expectedTurn: 1, renderedAt: at }] };
      if (spelling === "noTransport") delete data.transport;
      if (spelling === "badTime") data.providerOccurredAt = "bad";
      const body = JSON.stringify({ ...base, sessionId, data }).replace(/("(?:turnNumber|expectedTurn)":)1/g, "$1" + (spelling.startsWith("1") ? spelling : "1"));
      const store = new ThreadTranscriptStore(scratch);
      await mkdir(join(scratch, "threads"), { recursive: true });
      await writeFile(store.path, body + "\n");
      const outcome = await store.readCompletionLedger(sessionId).then(ledger => ({ ledger }), error => ({ message: error.message }));
      rebuilds.push({ sessionId, body, ...outcome });
    }
    expected.rebuilds = rebuilds;
    const index = new InstructionTargetIndex();
    const candidates = ["2026-12-15T12:00Z", "2026-12-15T12:59:59+01:00", "2026-12-15"].map((renderedAt, i) =>
      ({ instructionId: id(7 + i), expectedTurn: 1, renderedAt }));
    index.restore(worker, candidates);
    const record = InstructionRecordSchema.parse({ ...original, id: id(7) });
    const turn = { ...base, data: { ...base.data, providerOccurredAt: "2026-12-15T12:01Z" } };
    const ledger = { turns: [turn], completedTurns: 1, canonicalTurns: 1, instructionTargets: index.read(worker) };
    expected.minute = { candidates, record, ledger, receipt: indexedInstructionReceipt(record, ledger) };
  } finally { await rm(scratch, { recursive: true, force: true }); }
}

try {
  await catalog();
  await fleet();
  await bindings();
  await mailbox();
  await ownership();
  await notifications();
  await activity();
  await nativeLines();
  await boundNative();
  await failures();
  await writeFile(join(root, "expected.json"), JSON.stringify(expected) + "\n");
  await writeFile("native/broker/src/store/schemas.json", "{\n" + schemaEntries.join(",\n") + "\n}\n");
  const output = "native/broker/tests/fixtures/store/ts";
  await mkdir(output, { recursive: true });
  await cp(root, output, { recursive: true, filter: file => !file.includes(".sqlite") });
  console.log("Generated", output, Object.keys(expected), await readdir(output));
} finally { await rm(root, { recursive: true, force: true }); }
