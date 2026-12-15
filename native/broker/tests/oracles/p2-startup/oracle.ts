// From the repo root, Node 24: node --import tsx native/broker/tests/oracles/p2-startup/oracle.ts record
// Import tsx directly: the tsx CLI's parent IPC listener cannot bind in the worker sandbox.
import { fixes, projects } from "./fixes.js";
import { randomUUID } from "node:crypto";
import { appendFile, cp, mkdir, readFile, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { z } from "zod";
import { digest } from "../../../../../scripts/broker-parity/digest.js";
import { withSeed, type Sandbox } from "../../../../../scripts/broker-parity/fixtures.js";
import { Normalizer } from "../../../../../scripts/broker-parity/normalize.js";
import { id, at, renewal } from "../../../../../scripts/bench-state-fixtures.js";
import { ObservedWorkerCoordinationService } from "../../../../../src/broker/observed-worker-coordination.js";
import { activityMethods } from "../../../../../src/broker/server/activity-methods.js";
import { activityCoordinationStore } from "../../../../../src/orchestration/activity-coordination-store.js";
import { withActivitySink } from "../../../../../src/orchestration/activity-sink.js";
import { retainStartupThreads } from "../../../../../src/orchestration/startup-thread-retention.js";
import { AgentActivityStore } from "../../../../../src/persistence/agent-activity-store.js";
import { Journal } from "../../../../../src/persistence/journal.js";
import { tryAcquireFileLock } from "../../../../../src/persistence/journal-exclusivity.js";
import { OrchestratorNotificationStore } from "../../../../../src/persistence/orchestrator-notification-store.js";
import { ScoutReportStore } from "../../../../../src/persistence/scout-report-store.js";
import { SessionStore } from "../../../../../src/persistence/session-store.js";
import { composeStrigoiEvidence } from "../../../../../src/persistence/strigoi-evidence-runtime.js";
import { ThreadTranscriptStore } from "../../../../../src/persistence/thread-transcript-store.js";
import { WorkerCoordinationRuntime } from "../../../../../src/persistence/worker-coordination-runtime.js";
import { WorkerExecutionStore } from "../../../../../src/persistence/worker-execution-store.js";
import { loadBrokerRuntimeConfig } from "../../../../../src/runtime-config.js";

process.umask(0o077);
const originalCases = ["empty", "small", "legacy", "oversized", "retirement"] as const;
const cases = [...originalCases, "malformed", "malformedMigration"] as const;
type Case = typeof cases[number];
function seed<T>(name: Case, work: (sandbox: Sandbox) => Promise<T>) {
  return withSeed(name === "small" || name === "retirement" ? "small" : "empty", async sandbox => {
    if (name === "legacy" || name === "oversized") {
      const dir = join(sandbox.state, "activity");
      await mkdir(dir);
      const n = name === "legacy" ? 1 : 250;
      const lines = Array.from({ length: n }, (_, i) => JSON.stringify({
        schemaVersion: 1, eventId: id(i, 3), sequence: i + 1, sourceKey: "legacy:" + i,
        runId: id(1), workerId: id(1), sessionId: id(2), observedAt: at, kind: "worker.lifecycle",
        provenance: "broker", coverage: "complete-for-source", operation: "lifecycle", outcome: "observed",
        ...(n > 1 ? { payloadRef: "x".repeat(4096) } : {}),
      }) + "\n");
      await writeFile(join(dir, "activity.jsonl"), lines.join("") + "torn 雪");
      await writeFile(join(dir, "activity-health.json"), JSON.stringify({ dropped: 2, sequence: n }));
      await writeFile(join(sandbox.state, "worker-executions.jsonl"), "partial 雪");
    }
    if (name === "malformed" || name === "malformedMigration") {
      const row = renewal(0, 1, { ordinal: 1, sequence: 1 });
      const report = { ...row.events![0]!, eventId: "a\ud800" };
      const path = join(sandbox.state, "orchestration/worker-coordination-v1.jsonl");
      await mkdir(join(sandbox.state, "orchestration"));
      await writeFile(path, JSON.stringify({
        schemaVersion: 1, recordType: "worker-coordination.transaction", transactionId: id(1, 21), persistedAt: at,
        ...row, audits: [], events: [report],
      }) + "\n");
    }
    if (name === "malformedMigration") {
      const record = {
        provider: "codex", cwd: "/fixture/project", sandbox: "read-only", createdAt: at, updatedAt: at,
        id: id(3), generation: 1, name: "Synthetic thread", kind: "worker", executionState: "exited",
        detached: true, attachmentState: "detached", attentionState: "done", pid: 0, exitCode: 0,
        childIds: [], pinned: true, latestPreview: "Synthetic response",
      };
      const path = new SessionStore(sandbox.state).path;
      await mkdir(join(sandbox.state, "sessions"));
      await writeFile(path, JSON.stringify({ recordType: "session.snapshot", eventId: id(3, 6), persistedAt: at, record }) + "\n");
    }
    if (name === "retirement") {
      const dir = join(sandbox.state, "activity");
      await mkdir(dir);
      // First fresh observation must retire the old event, then remember a
      // missing session only once and project both stages of the handoff.
      await writeFile(join(dir, "activity.jsonl"), JSON.stringify({
        schemaVersion: 1, eventId: id(1, 21), sequence: 1, sourceKey: "coordination:old",
        runId: id(1), workerId: id(1), sessionId: id(2), observedAt: "2001-01-01T00:00:00.000Z",
        kind: "worker.lifecycle", provenance: "broker", coverage: "complete-for-source", operation: "lifecycle",
      }) + "\n");
      const audit = renewal(0, 4).audits![0]!;
      await appendFile(join(sandbox.state, "orchestration/worker-coordination-v1.jsonl"), JSON.stringify({
        schemaVersion: 1, recordType: "worker-coordination.transaction", transactionId: id(21, 21), persistedAt: at,
        audits: [{ ...audit, subjectId: id(21), auditId: id(21, 22) }],
        handoffs: [{ schemaVersion: 1, handoffId: id(21, 23), issuedBy: audit.actor, recipient: audit.actor,
          recipientSessionId: id(0), issuedAt: at, directive: "offline", state: "acknowledged", acknowledgedAt: at,
          manifest: [{ workerId: id(2), taskId: id(2), lifecycle: "working" }] }],
      }) + "\n");
    }
    return work(sandbox);
  });
}

async function tree(home: string, root: string) {
  const normalizer = new Normalizer(home);
  const result = await digest(root, normalizer);
  const modes: Record<string, number> = {};
  // Reuse the digest aliases for execution evidence names.
  const { readdir } = await import("node:fs/promises");
  for (const path of ["", ...await readdir(root, { recursive: true })].sort()) {
    modes[normalizer.text(path)] = (await stat(join(root, path))).mode & 0o777;
  }
  return { ...result, modes };
}

// These are main.ts' offline composition pieces. No listen, provider, git,
// notification-feed publication (p2-notify) or external runtime initialization.
async function startup({ state, socket }: Sandbox) {
  const release = await tryAcquireFileLock(join(state, "broker.lock.sqlite"));
  if (!release) throw new Error("unexpected contention");
  try {
    await new OrchestratorNotificationStore(state).load();
    const evidence = composeStrigoiEvidence(state);
    const journal = new Journal(state);
    const local = await AgentActivityStore.open(join(state, "activity"));
    const transcripts = new ThreadTranscriptStore(state, { continuity: evidence.transcriptContinuity });
    await transcripts.init();
    const config = loadBrokerRuntimeConfig(join(state, "config.json"));
    const activity = withActivitySink(local);
    const catalog = new SessionStore(state);
    const recoveredSessions = await retainStartupThreads({
      ...await evidence.startup(transcripts, catalog), catalog, scoutReports: new ScoutReportStore(state),
      claudeBindings: transcripts,
    }, config.threadRetention);
    await WorkerExecutionStore.open(state);
    await projects(state).seed(recoveredSessions.map(record => record.cwd));
    const coordination = new WorkerCoordinationRuntime({
      stateDirectory: state, recoveredSessions, orchestrators: evidence.orchestratorStore,
      createService: store => new ObservedWorkerCoordinationService({ store: activityCoordinationStore(store, activity) }),
    });
    await coordination.start();
    await journal.append({ id: randomUUID(), type: "broker.started", occurredAt: new Date().toISOString(),
      data: { socketPath: socket, pid: process.pid } });
    await journal.append({ id: randomUUID(), type: "broker.shutdown", occurredAt: new Date().toISOString(),
      data: { reason: "request", pid: process.pid } });
    await evidence.instructionStore.close();
    const health = local.health();
    await local.close();
    return health;
  } finally { release(); }
}

async function pins({ home, state }: Sandbox) {
  const dir = join(state, "activity");
  const activity = await AgentActivityStore.open(dir);
  const pin = activityMethods["activity.pin"]!;
  const calls = [];
  for (const params of [
    null, [], {}, { runId: 7, pinned: null }, { runId: "?", pinned: "yes", extra: true, another: 3 },
    { runId: id(1), pinned: true, other: 1 }, { runId: id(1), pinned: true },
    { runId: "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF", pinned: true },
    { pinned: true, runId: id(2) }, { runId: id(1), pinned: true }, { runId: id(1), pinned: false },
    { runId: id(1), pinned: true }, { runId: id(9), pinned: false },
  ]) {
    try {
      const result = await pin({ options: { activity } } as never, {} as never, { params } as never);
      calls.push({ params, result, bytes: await readFile(join(dir, "activity-pins.json"), "utf8") });
    } catch (e) {
      if (!(e instanceof z.ZodError)) throw e;
      calls.push({ params, error: { code: "INVALID_REQUEST", message: e.message } });
    }
  }
  await activity.close();
  return { calls, tree: await tree(home, state) };
}

const [, , action, name, home] = process.argv;
if (action === "record-fixes") {
  const expected: Record<string, unknown> = await fixes();
  for (const name of ["malformed", "malformedMigration", "retirement"] as const) {
    expected[name] = await seed(name, async sandbox => {
      const runs = [];
      for (let i = 0; i < 2; i++) {
        const { retained, dropped } = await startup(sandbox);
        const { files } = await tree(sandbox.home, sandbox.state);
        const activity = Object.fromEntries(Object.entries(files).filter(([key]) => key.startsWith("activity/")));
        // The migration audit's random ID contributes to the source key and
        // hash. Compare health and checkpoint absence for that case.
        runs.push(name === "malformedMigration"
          ? { retained, dropped, watermark: "activity/activity-projection.json" in activity }
          : { retained, dropped, activity });
      }
      return runs;
    });
  }
  await writeFile(new URL("fixes.json", import.meta.url), JSON.stringify(expected, null, 2) + "\n");
} else if (action === "record") {
  const expected: Record<string, unknown> = {};
  for (const name of originalCases) expected[name] = await seed(name, async sandbox => {
    await startup(sandbox);
    return tree(sandbox.home, sandbox.state);
  });
  expected.pins = await seed("empty", pins);
  await writeFile(new URL("expected.json", import.meta.url), JSON.stringify(expected, null, 2) + "\n");
} else if (action === "seed" && cases.includes(name as Case) && home) {
  await seed(name as Case, sandbox => cp(sandbox.state, join(home, "state"), { recursive: true, force: false, errorOnExist: true }));
} else if (action === "digest" && home) {
  console.log(JSON.stringify(await tree(home, join(home, "state"))));
} else throw new Error("Expected record, seed or digest");
